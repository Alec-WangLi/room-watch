// room-watch desktop app core logic (P3c): people management, settings
// read/write with masking, monitor control, notify test, autostart wrapper.
// Tauri command wrappers live in src/main.rs; everything here is testable
// without a webview.
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use rw_core::{load_config_with_root, AppConfig, DataPaths};
use rw_vision::{ClusterConfig, Embedding, PersonKind, StrangerIndex, TemplateStore, EMBED_DIM};

pub mod updater;
pub mod people;
pub mod storage_ops;
pub mod voice_rules;

pub use storage_ops::{
    build_event_where, delete_events_impl, delete_events_with, event_by_id_impl, get_storage_stats_impl,
    list_event_ids_impl, list_events_filtered_impl, preview_delete_events_impl, run_auto_cleanup_now_impl,
    EventFilter, StorageStatsDto,
};
pub use rw_core::retention::{CleanupRunDto, DeletePreviewDto, DeleteSummaryDto};

pub const MAX_REPS: usize = 8;
/// 追加模板时与该身份已有模板的余弦去重阈值（≥ 视为同一张脸，跳过）
pub const TEMPLATE_DEDUP_COS: f32 = 0.95;
/// 每个身份（模板 kind + 称呼）的模板条目上限（含 enroll 原始条目）
pub const TEMPLATE_CAP_PER_IDENTITY: usize = 24;
/// 模板库里没有任何 owner 条目时的默认本人称呼
pub const DEFAULT_OWNER_NAME: &str = "本人";

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------- app state

#[derive(Clone)]
pub struct AppState {
    pub root: PathBuf,
    pub config_path: PathBuf,
    pub paths: DataPaths,
    pub version: String,
    pub tool_dir: PathBuf,
    /// F7-B2 应用内更新下载进度（前端轮询 get_update_progress）
    pub update_progress: updater::SharedProgress,
}

impl AppState {
    pub fn new(root: PathBuf) -> Self {
        let config_path = root.join("config.yaml");
        let paths = DataPaths::new(root.clone());
        let tool_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            root,
            config_path,
            paths,
            version: env!("CARGO_PKG_VERSION").to_string(),
            tool_dir,
            update_progress: updater::new_progress(),
        }
    }

    pub fn with_tool_dir(mut self, dir: PathBuf) -> Self {
        self.tool_dir = dir;
        self
    }

    /// 当前配置解析后的事件/录像库路径（含自定义 `outbox.database`，失败回退默认）。
    pub fn outbox_db(&self) -> PathBuf {
        rw_core::paths::configured_data_dirs(&self.root).1
    }

    /// 当前配置解析后的抓拍根目录（含自定义 `snapshot.dir`，失败回退默认 `data/captures`）。
    pub fn captures_dir(&self) -> PathBuf {
        rw_core::paths::configured_data_dirs(&self.root).0
    }

    /// 媒体白名单/asset scope 允许目录：默认 captures、当前配置 captures、`data/identity`（去重保序）。
    pub fn allowed_media_dirs(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for d in [self.paths.captures_dir(), self.captures_dir(), self.paths.identity_dir()] {
            if !out.contains(&d) {
                out.push(d);
            }
        }
        out
    }

    pub fn base_dirs(&self) -> Vec<PathBuf> {
        self.allowed_media_dirs()
    }

    /// Resolve a stored media path (absolute or relative to root) and only
    /// accept it when it stays inside `data/captures` or `data/identity`.
    pub fn safe_media(&self, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let p = Path::new(trimmed);
        let joined = if p.is_absolute() { p.to_path_buf() } else { self.root.join(p) };
        let norm = normalize_lexical(&joined)?;
        let allowed = self.base_dirs().iter().any(|b| {
            normalize_lexical(b).map(|bn| is_under(&bn, &norm)).unwrap_or(false)
        });
        if !allowed {
            return None;
        }
        Some(norm.to_string_lossy().replace('\\', "/"))
    }

    /// 使用指导向导的状态目录：`<root>/var/state`（asset 协议只读放行此目录）。
    pub fn preview_state_dir(&self) -> PathBuf {
        self.root.join("var").join("state")
    }

    /// 只放行 `<root>/var/state` 下的 `probe_*.jpg` 与 `enroll_shot.jpg`；显式拒绝 `..`。
    pub fn safe_state_media(&self, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let p = Path::new(trimmed);
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return None;
        }
        let joined = if p.is_absolute() { p.to_path_buf() } else { self.root.join(p) };
        let norm = normalize_lexical(&joined)?;
        let base = normalize_lexical(&self.preview_state_dir())?;
        if !is_under(&base, &norm) {
            return None;
        }
        let name = norm.file_name()?.to_str()?.to_ascii_lowercase();
        let allowed = name == "enroll_shot.jpg" || (name.starts_with("probe_") && name.ends_with(".jpg"));
        if !allowed {
            return None;
        }
        Some(norm.to_string_lossy().replace('\\', "/"))
    }
}

// ---------------------------------------------------------------- dist defaults (P3d)

/// 内嵌默认配置模板：打包目录首次运行时自动写出为 `<root>/config.yaml`。
pub const DEFAULT_CONFIG_YAML: &str = include_str!("../default-config.yaml");

/// 解析数据根（含安装模式，见 `resolve_root_from_with`）。
/// 测试/调用方可传 localappdata 覆盖环境变量。
pub fn resolve_root_from_with(
    args: &[String],
    env_root: Option<&str>,
    exe_path: Option<&Path>,
    localappdata: Option<&str>,
) -> Option<PathBuf> {
    let mut i = 0usize;
    while i < args.len() {
        if args[i] == "--root" {
            if let Some(v) = args.get(i + 1) {
                if !v.trim().is_empty() {
                    return Some(PathBuf::from(v));
                }
            }
        } else if let Some(v) = args[i].strip_prefix("--root=") {
            if !v.trim().is_empty() {
                return Some(PathBuf::from(v));
            }
        }
        i += 1;
    }
    if let Some(v) = env_root {
        let t = v.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    let exe_dir = exe_path
        .and_then(|p| p.parent())
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.to_path_buf());
    if let Some(dir) = &exe_dir {
        // 安装模式：exe 同目录存在 installed.flag → 数据根固定为 %LOCALAPPDATA%\room-watch
        if dir.join("installed.flag").is_file() {
            if let Some(lad) = localappdata.map(|s| s.trim()).filter(|s| !s.is_empty()) {
                return Some(PathBuf::from(lad).join("room-watch"));
            }
        }
    }
    exe_dir
}

/// 解析数据根：`--root DIR` / `--root=DIR` > 环境变量 `RW_ROOT` >
/// 若 `exe_dir/installed.flag` 存在则 `%LOCALAPPDATA%\room-watch`（空/无则回落 exe 目录）>
/// 否则 exe 所在目录（便携模式）。全部缺失时返回 None（调用方回退当前目录）。
pub fn resolve_root_from(args: &[String], env_root: Option<&str>, exe_path: Option<&Path>) -> Option<PathBuf> {
    let lad = std::env::var("LOCALAPPDATA").ok();
    resolve_root_from_with(args, env_root, exe_path, lad.as_deref())
}

/// 安装模式下模板里 `models/` 前缀替换为目标目录（如 `<exe_dir>/models/`）。
pub fn installed_model_prefix(exe_dir: &Path) -> String {
    let dir = exe_dir.to_string_lossy().replace('\\', "/");
    let dir = dir.trim_end_matches('/');
    format!("{dir}/models/")
}

/// 把默认配置模板里的 `models/` 前缀替换为 `model_prefix`（正斜杠目录，如 `C:/app/models/`）。
/// `data/`、`var/` 等其余相对路径保持不变（仍相对数据根）。
pub fn render_default_config(template: &str, model_prefix: &str) -> String {
    let mut p = model_prefix.trim().replace('\\', "/");
    while p.ends_with('/') {
        p.pop();
    }
    let repl = format!("{p}/");
    template.replace("models/", &repl)
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (normalize_lexical(a), normalize_lexical(b)) {
        (Some(x), Some(y)) => path_key(&x) == path_key(&y),
        _ => false,
    }
}

/// `ensure_default_config` 的可测版本：显式传入 exe 目录与 LOCALAPPDATA。
/// 安装模式下（exe 目录有 installed.flag 且 root == `<LOCALAPPDATA>/room-watch`）写入的
/// 默认配置把模型路径改为安装目录绝对路径。
pub fn ensure_default_config_with(
    root: &Path,
    exe_dir: Option<&Path>,
    localappdata: Option<&str>,
) -> Result<bool, String> {
    let path = root.join("config.yaml");
    if path.exists() {
        return Ok(false);
    }
    let installed = match (exe_dir, localappdata.map(|s| s.trim()).filter(|s| !s.is_empty())) {
        (Some(dir), Some(lad)) => {
            dir.join("installed.flag").is_file() && same_path(root, &PathBuf::from(lad).join("room-watch"))
        }
        _ => false,
    };
    let body = if installed {
        render_default_config(DEFAULT_CONFIG_YAML, &installed_model_prefix(exe_dir.unwrap()))
    } else {
        DEFAULT_CONFIG_YAML.to_string()
    };
    fs::create_dir_all(root).map_err(|e| format!("创建数据目录失败 {}：{e}", root.display()))?;
    fs::write(&path, body).map_err(|e| format!("写入默认配置失败 {}：{e}", path.display()))?;
    Ok(true)
}

/// 首次运行：`<root>/config.yaml` 不存在时写入内嵌默认模板；已存在不覆盖。
/// 返回 `true` 表示本次新建了配置。
pub fn ensure_default_config(root: &Path) -> Result<bool, String> {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let lad = std::env::var("LOCALAPPDATA").ok();
    ensure_default_config_with(root, exe_dir.as_deref(), lad.as_deref())
}

// ---------------------------------------------------------------- path helpers

/// Lexical path normalization (no filesystem access): drops `.`, resolves `..`.
pub fn normalize_lexical(p: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    Some(out)
}

fn path_key(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if cfg!(windows) { s.to_lowercase() } else { s }
}

pub fn is_under(base: &Path, p: &Path) -> bool {
    let b = path_key(base);
    let t = path_key(p);
    let b = b.trim_end_matches('/');
    if b.is_empty() {
        return false;
    }
    t == b || t.starts_with(&format!("{b}/"))
}

// ---------------------------------------------------------------- status / events / captures / vision summary

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AgentRecentEvent {
    pub id: i64,
    pub ts_ms: i64,
    pub at: String,
    pub kind: String,
    pub label: String,
    pub name: Option<String>,
    pub hits: u32,
    pub prompt: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AgentStatus {
    pub online: bool,
    pub state: String,
    pub pid: Option<u32>,
    pub pid_alive: bool,
    pub heartbeat_fresh: bool,
    pub heartbeat_age_seconds: Option<f64>,
    pub stale_after_seconds: u64,
    pub started_at: Option<String>,
    pub heartbeat_at: Option<String>,
    pub source: Option<String>,
    pub frames: Option<u64>,
    pub events_today: Option<u64>,
    pub last_event_at: Option<String>,
    pub last_error: Option<String>,
    pub dry_run: Option<bool>,
    pub recording: Option<bool>,
    pub paused: bool,
    pub stop_requested: bool,
    pub recent_events: Vec<AgentRecentEvent>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusPayload {
    pub online: bool,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub paused: bool,
    pub heartbeat_fresh: bool,
    pub heartbeat_age_seconds: Option<f64>,
    pub stale_after_seconds: u64,
    pub started_at: Option<String>,
    pub heartbeat_at: Option<String>,
    pub source: Option<String>,
    pub frames: Option<u64>,
    pub events_today: Option<u64>,
    pub last_event_at: Option<String>,
    pub last_error: Option<String>,
    pub dry_run: Option<bool>,
    pub recording: Option<bool>,
    pub note: Option<String>,
    pub recent_events: Vec<AgentRecentEvent>,
    /// F7-B2：`<root>/var/state/desired_state.json` 的 desired（用户期望监控开启）
    pub desired_running: bool,
}

impl StatusPayload {
    pub fn err(msg: String) -> Self {
        Self {
            online: false,
            state: "offline".into(),
            error: Some(msg),
            paused: false,
            heartbeat_fresh: false,
            heartbeat_age_seconds: None,
            stale_after_seconds: 0,
            started_at: None,
            heartbeat_at: None,
            source: None,
            frames: None,
            events_today: None,
            last_event_at: None,
            last_error: None,
            dry_run: None,
            recording: None,
            note: None,
            recent_events: Vec::new(),
            desired_running: false,
        }
    }
}

impl From<AgentStatus> for StatusPayload {
    fn from(s: AgentStatus) -> Self {
        Self {
            online: s.online,
            state: if s.state.is_empty() { "offline".into() } else { s.state },
            error: None,
            paused: s.paused,
            heartbeat_fresh: s.heartbeat_fresh,
            heartbeat_age_seconds: s.heartbeat_age_seconds,
            stale_after_seconds: s.stale_after_seconds,
            started_at: s.started_at,
            heartbeat_at: s.heartbeat_at,
            source: s.source,
            frames: s.frames,
            events_today: s.events_today,
            last_event_at: s.last_event_at,
            last_error: s.last_error,
            dry_run: s.dry_run,
            recording: s.recording,
            note: s.note,
            recent_events: s.recent_events,
            desired_running: false,
        }
    }
}

/// 读 `<root>/var/state/desired_state.json` 的 `desired`（缺失 / 损坏 → false）。
pub fn read_desired_running(root: &Path) -> bool {
    let path = root.join("var").join("state").join("desired_state.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("desired").and_then(|d| d.as_bool()))
        .unwrap_or(false)
}

pub fn run_status(state: &AppState) -> StatusPayload {
    let Some(cli) = resolve_tool(state, "rw-agent-cli.exe") else {
        let mut p = StatusPayload::err("未找到 rw-agent-cli.exe（应与 rw-app 位于同一目录）".into());
        p.desired_running = read_desired_running(&state.root);
        return p;
    };
    let args: Vec<String> = vec![
        "status".into(),
        "--json".into(),
        "--root".into(),
        state.root.to_string_lossy().to_string(),
    ];
    let mut payload = match run_tool(&cli, &args, Duration::from_secs(10)) {
        Ok(out) => {
            let txt = out.stdout.trim();
            if txt.is_empty() {
                StatusPayload::err(format!(
                    "rw-agent-cli 无输出（exit={}）：{}",
                    out.code,
                    out.stderr.trim()
                ))
            } else {
                match serde_json::from_str::<AgentStatus>(txt) {
                    Ok(st) => StatusPayload::from(st),
                    Err(e) => StatusPayload::err(format!("agent 状态输出无法解析：{e}")),
                }
            }
        }
        Err(e) => StatusPayload::err(e),
    };
    payload.desired_running = read_desired_running(&state.root);
    payload
}

#[derive(Debug, Clone, Serialize)]
pub struct EventRow {
    pub id: i64,
    pub ts_ms: i64,
    pub kind: String,
    pub label: String,
    pub name: Option<String>,
    pub hits: u32,
    pub prompt: bool,
    pub snapshot_path: Option<String>,
    pub video_path: Option<String>,
    /// 录像仍在写入/收尾中（前端显示「录像生成中」不可点）
    pub video_pending: bool,
}

fn sidecar_path(video: &Path, suffix: &str) -> PathBuf {
    let mut s = video.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// 录像展示状态：返回 `(可播放路径, 是否生成中)`。
/// 仅 `.ready` 存在且 mp4 非空才可播（完成标记优先于残留 sidecar）；
/// 无 `.ready` 但 `.recording` 新鲜活跃（mtime < 60s）显示生成中；陈旧 `.recording` 或孤儿 mp4 均不可播不转圈。
pub fn video_media_state(state: &AppState, raw: &str) -> (Option<String>, bool) {
    let Some(norm) = state.safe_media(raw) else {
        return (None, false);
    };
    let p = PathBuf::from(&norm);
    let non_empty = fs::metadata(&p).map(|m| m.is_file() && m.len() > 0).unwrap_or(false);
    if non_empty && sidecar_path(&p, ".ready").is_file() {
        return (Some(norm), false);
    }
    let rec_marker = sidecar_path(&p, ".recording");
    if rec_marker.is_file() && rw_core::retention::is_recording_active(&rec_marker, now_ms()) {
        return (None, true);
    }
    (None, false)
}

pub fn list_events_impl(state: &AppState, limit: u32, offset: u32) -> Result<Vec<EventRow>, String> {
    list_events_filtered_impl(state, limit, offset, None)
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptureItem {
    pub time: String,
    pub jpg: String,
    pub mp4: Option<String>,
    /// 录像仍在写入/收尾中（前端显示「录像生成中」）
    pub mp4_pending: bool,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptureDay {
    pub date: String,
    pub items: Vec<CaptureItem>,
}

fn is_date_name(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[4] == b'-'
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[7] == b'-'
        && b[8..10].iter().all(|c| c.is_ascii_digit())
}

pub fn list_captures_impl(state: &AppState, limit: u32) -> Result<Vec<CaptureDay>, String> {
    let base = state.captures_dir();
    let max = if limit == 0 { 100 } else { limit.min(2000) } as usize;
    if !base.exists() {
        // 全新数据根：真没有抓拍，不是读取失败
        return Ok(Vec::new());
    }
    let rd = fs::read_dir(&base).map_err(|e| format!("读取抓拍目录失败：{}：{e}", base.display()))?;
    let mut dates: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| is_date_name(n))
        .collect();
    dates.sort_by(|a, b| b.cmp(a));

    let mut days = Vec::new();
    let mut total = 0usize;
    for date in dates {
        if total >= max {
            break;
        }
        let day_dir = base.join(&date);
        let Ok(rd) = fs::read_dir(&day_dir) else {
            continue;
        };
        let mut lower_paths: HashMap<String, PathBuf> = HashMap::new();
        let mut jpgs: Vec<(String, String, PathBuf, u64)> = Vec::new();
        for e in rd.flatten() {
            if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            let lower = name.to_ascii_lowercase();
            let path = e.path();
            lower_paths.insert(lower.clone(), path.clone());
            if let Some(stem_lower) = lower.strip_suffix(".jpg") {
                let bytes = e.metadata().map(|m| m.len()).unwrap_or(0);
                let time = name[..name.len() - 4].to_string();
                jpgs.push((stem_lower.to_string(), time, path, bytes));
            }
        }
        jpgs.sort_by(|a, b| b.1.cmp(&a.1));
        let mut items = Vec::new();
        for (stem_lower, time, jpg_path, bytes) in jpgs {
            if total >= max {
                break;
            }
            let mp4_key = format!("{stem_lower}.mp4");
            let mp4_path = lower_paths.get(&mp4_key);
            let non_empty = mp4_path
                .map(|p| fs::metadata(p).map(|m| m.is_file() && m.len() > 0).unwrap_or(false))
                .unwrap_or(false);
            let has_ready = lower_paths.contains_key(&format!("{mp4_key}.ready"));
            let rec_active = lower_paths
                .get(&format!("{mp4_key}.recording"))
                .map(|p| rw_core::retention::is_recording_active(p, now_ms()))
                .unwrap_or(false);
            let (mp4, pending) = if non_empty && has_ready {
                (mp4_path.map(|p| p.to_string_lossy().replace('\\', "/")), false)
            } else if rec_active {
                (None, true)
            } else {
                (None, false)
            };
            items.push(CaptureItem {
                time,
                jpg: jpg_path.to_string_lossy().replace('\\', "/"),
                mp4,
                mp4_pending: pending,
                bytes,
            });
            total += 1;
        }
        if !items.is_empty() {
            days.push(CaptureDay { date, items });
        }
    }
    Ok(days)
}

#[derive(Debug, Clone, Serialize)]
pub struct StrangerRow {
    pub cluster_id: i64,
    pub person_id: i64,
    pub hits: u32,
    pub first_seen: i64,
    pub last_seen: i64,
    pub best_face_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VisionSummary {
    pub available: bool,
    pub stranger_pending: u32,
    pub strangers: Vec<StrangerRow>,
    pub error: Option<String>,
}

pub fn vision_summary_impl(state: &AppState) -> VisionSummary {
    let db = state.paths.vision_db();
    if !db.exists() {
        return VisionSummary { available: false, stranger_pending: 0, strangers: Vec::new(), error: None };
    }
    let res = (|| -> Result<Vec<StrangerRow>, String> {
        let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("打开识别库失败：{e}"))?;
        let _ = conn.busy_timeout(Duration::from_millis(2000));
        let mut stmt = conn
            .prepare(
                "SELECT c.id, c.person_id, c.hits, c.first_seen, c.last_seen, c.best_face_path \
                 FROM clusters c JOIN persons p ON p.id = c.person_id \
                 WHERE p.kind = 'stranger' ORDER BY c.last_seen DESC, c.id DESC",
            )
            .map_err(|e| format!("查询待辨认人物失败：{e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(|e| format!("查询待辨认人物失败：{e}"))?;
        let mut out = Vec::new();
        for row in rows {
            let (cluster_id, person_id, hits, first_seen, last_seen, face) =
                row.map_err(|e| format!("读取待辨认人物失败：{e}"))?;
            out.push(StrangerRow {
                cluster_id,
                person_id,
                hits: hits.max(0) as u32,
                first_seen,
                last_seen,
                best_face_path: face.as_deref().and_then(|s| state.safe_media(s)),
            });
        }
        Ok(out)
    })();
    match res {
        Ok(v) => VisionSummary { available: true, stranger_pending: v.len() as u32, strangers: v, error: None },
        Err(e) => VisionSummary { available: false, stranger_pending: 0, strangers: Vec::new(), error: Some(e) },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AppInfo {
    pub root: String,
    pub config_path: String,
    pub version: String,
    pub config_loaded: bool,
    pub config_error: Option<String>,
    pub selftest_page: Option<String>,
    /// 是否自检模式（RW_UI_SELFTEST=1 或 --selftest）；前端据此不自动弹出首次引导。
    pub selftest: bool,
    pub installed_layout: bool,
}

pub fn app_info_impl(state: &AppState) -> AppInfo {
    let (loaded, err) = if state.config_path.exists() {
        match load_config_with_root(&state.config_path, Some(&state.root)) {
            Ok(_) => (true, None),
            Err(e) => (false, Some(e)),
        }
    } else {
        (false, Some(format!("未找到配置文件：{}", state.config_path.display())))
    };
    let selftest_page = std::env::var("RW_UI_SELFTEST_PAGE")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "overview" | "people" | "album" | "events" | "settings"));
    let selftest = std::env::var("RW_UI_SELFTEST").map(|v| v == "1").unwrap_or(false)
        || std::env::args().any(|a| a == "--selftest");
    AppInfo {
        root: state.root.to_string_lossy().replace('\\', "/"),
        config_path: state.config_path.to_string_lossy().replace('\\', "/"),
        version: state.version.clone(),
        config_loaded: loaded,
        config_error: err,
        selftest_page,
        selftest,
        installed_layout: updater::is_installed_layout(&state.tool_dir),
    }
}

// ---------------------------------------------------------------- template library (data/identity/templates.json)

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateEntry {
    pub name: String,
    pub kind: String,
    pub variant: String,
    pub emb: Vec<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TemplateFile {
    #[serde(default)]
    pub templates: Vec<TemplateEntry>,
}

pub fn template_path(state: &AppState, cfg: &AppConfig) -> PathBuf {
    let from_cfg = cfg
        .identity
        .as_ref()
        .and_then(|v| v.get("store").or_else(|| v.get("templates")))
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| rw_core::paths::resolve_from(&state.root, s));
    from_cfg.unwrap_or_else(|| state.paths.identity_dir().join("templates.json"))
}

pub fn load_template_file(path: &Path) -> Result<TemplateFile, String> {
    if !path.exists() {
        return Ok(TemplateFile::default());
    }
    let s = fs::read_to_string(path).map_err(|e| format!("读取模板库失败 {}：{e}", path.display()))?;
    if s.trim().is_empty() {
        return Ok(TemplateFile::default());
    }
    serde_json::from_str::<TemplateFile>(&s).map_err(|e| format!("解析模板库失败 {}：{e}", path.display()))
}

pub fn save_template_file(path: &Path, file: &TemplateFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("创建模板目录失败 {}：{e}", parent.display()))?;
        }
    }
    let body = serde_json::to_string_pretty(file).map_err(|e| format!("序列化模板库失败：{e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &body).map_err(|e| format!("写入模板库临时文件失败：{e}"))?;
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        fs::write(path, &body).map_err(|e| format!("写入模板库失败 {}：{e}", path.display()))?;
    }
    Ok(())
}

/// 把模板文件转成 rw-vision `TemplateStore`（用于验证新模板能被 best_match 命中）。
pub fn template_store_from_file(file: &TemplateFile) -> Result<TemplateStore, String> {
    let mut store = TemplateStore::new();
    for t in &file.templates {
        let kind = PersonKind::from_str(&t.kind).ok_or_else(|| format!("模板库 kind 非法：{}", t.kind))?;
        let mut v = [0f32; EMBED_DIM];
        let n = t.emb.len().min(EMBED_DIM);
        v[..n].copy_from_slice(&t.emb[..n]);
        store.add(&t.name, kind, Embedding(v), &t.variant);
    }
    Ok(store)
}

fn emb_blob_to_embedding(b: &[u8]) -> Embedding {
    let mut v = [0f32; EMBED_DIM];
    let n = (b.len() / 4).min(EMBED_DIM);
    for i in 0..n {
        let mut a = [0u8; 4];
        a.copy_from_slice(&b[i * 4..i * 4 + 4]);
        v[i] = f32::from_le_bytes(a);
    }
    Embedding(v).l2_normalized()
}

// ---------------------------------------------------------------- people

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct OwnerInfo {
    pub registered: bool,
    pub name: Option<String>,
    pub templates_count: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PersonCard {
    pub person_id: i64,
    pub cluster_id: i64,
    pub kind: String,
    pub name: Option<String>,
    pub hits: u32,
    pub first_seen: i64,
    pub last_seen: i64,
    pub best_face_path: Option<String>,
    pub prompted_at: Option<i64>,
    pub embeddings_count: u32,
    pub recent_embedding_id: Option<i64>,
    pub templates_count: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeoplePayload {
    pub available: bool,
    pub error: Option<String>,
    pub owner: OwnerInfo,
    pub people: Vec<PersonCard>,
}

pub fn list_people_impl(state: &AppState) -> PeoplePayload {
    let cfg = load_config_with_root(&state.config_path, Some(&state.root)).unwrap_or_default();
    let tpl_path = template_path(state, &cfg);
    let mut error: Option<String> = None;
    let file = match load_template_file(&tpl_path) {
        Ok(f) => f,
        Err(e) => {
            error = Some(e);
            TemplateFile::default()
        }
    };
    let mut counts: HashMap<String, u32> = HashMap::new();
    for t in &file.templates {
        *counts.entry(t.name.clone()).or_insert(0) += 1;
    }
    let mut owner = OwnerInfo::default();
    if let Some(t) = file.templates.iter().find(|t| t.kind == "owner") {
        owner.registered = true;
        owner.name = Some(t.name.clone());
        owner.templates_count = file.templates.iter().filter(|x| x.kind == "owner" && x.name == t.name).count() as u32;
    }

    let db = state.paths.vision_db();
    if !db.exists() {
        return PeoplePayload { available: false, error, owner, people: Vec::new() };
    }
    let res = (|| -> Result<Vec<PersonCard>, String> {
        let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("打开识别库失败：{e}"))?;
        let _ = conn.busy_timeout(Duration::from_millis(2000));
        let mut stmt = conn
            .prepare(
                "SELECT p.id, p.kind, p.name, c.id, c.hits, c.first_seen, c.last_seen, c.best_face_path, c.prompted_at, \
                 (SELECT COUNT(*) FROM embeddings e WHERE e.cluster_id = c.id), \
                 (SELECT MAX(e.id) FROM embeddings e WHERE e.cluster_id = c.id) \
                 FROM persons p JOIN clusters c ON c.person_id = p.id \
                 ORDER BY CASE p.kind WHEN 'owner' THEN 0 WHEN 'family' THEN 1 WHEN 'guest' THEN 2 WHEN 'known' THEN 3 \
                          WHEN 'stranger' THEN 4 WHEN 'ignored' THEN 5 WHEN 'blocked' THEN 6 ELSE 7 END, c.last_seen DESC, c.id DESC",
            )
            .map_err(|e| format!("查询人物失败：{e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, Option<i64>>(10)?,
                ))
            })
            .map_err(|e| format!("查询人物失败：{e}"))?;
        let mut out = Vec::new();
        for row in rows {
            let (person_id, kind, name, cluster_id, hits, first_seen, last_seen, face, prompted_at, emb_count, recent_emb) =
                row.map_err(|e| format!("读取人物失败：{e}"))?;
            out.push(PersonCard {
                person_id,
                cluster_id,
                kind,
                templates_count: name.as_ref().and_then(|n| counts.get(n).copied()).unwrap_or(0),
                name,
                hits: hits.max(0) as u32,
                first_seen,
                last_seen,
                best_face_path: face.as_deref().and_then(|s| state.safe_media(s)),
                prompted_at,
                embeddings_count: emb_count.max(0) as u32,
                recent_embedding_id: recent_emb,
            });
        }
        Ok(out)
    })();
    match res {
        Ok(people) => {
            if owner.name.is_none() {
                if let Some(p) = people.iter().find(|p| p.kind == "owner") {
                    owner.registered = true;
                    owner.name = p.name.clone();
                    owner.templates_count = p.templates_count;
                }
            }
            PeoplePayload { available: true, error, owner, people }
        }
        Err(e) => PeoplePayload { available: false, error: Some(e), owner, people: Vec::new() },
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct MarkPersonReq {
    pub person_id: i64,
    pub cluster_id: i64,
    pub action: String,
    pub name: Option<String>,
    pub kind: Option<String>,
    pub embedding_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MarkResult {
    pub ok: bool,
    pub action: String,
    pub person_id: i64,
    pub cluster_id: Option<i64>,
    pub new_cluster_id: Option<i64>,
    pub new_person_id: Option<i64>,
    pub name: Option<String>,
    pub message: String,
    pub templates_added: u32,
    /// 写入后该身份（kind + 称呼）的模板总数
    pub templates_total: u32,
    /// 因余弦去重或达到上限而未追加的条数
    pub templates_skipped: u32,
    /// 该身份模板已达上限（TEMPLATE_CAP_PER_IDENTITY）
    pub templates_capped: bool,
}

/// 现有 owner 模板的称呼（templates.json 里首个 kind=="owner" 的 name）。
fn existing_owner_name(file: &TemplateFile) -> Option<String> {
    file.templates.iter().find(|t| t.kind == "owner").map(|t| t.name.clone())
}

/// 判断模板是否归属指定人物（显式 person_id 优先，旧无归属模板按 cluster_id / 旧名+旧 kind 兼容判定）。
pub(crate) fn template_belongs_to_person(
    t: &TemplateEntry,
    pid: i64,
    cluster_id: Option<i64>,
    old_name: Option<&str>,
    old_kind: &str,
) -> bool {
    if let Some(tpid) = t.person_id {
        return tpid == pid;
    }
    if let Some(cid) = cluster_id {
        if t.cluster_id == Some(cid) {
            return true;
        }
    }
    if let Some(on) = old_name.filter(|s| !s.trim().is_empty()) {
        if t.name == on {
            if old_kind == "owner" {
                return t.kind == "owner";
            }
            if matches!(old_kind, "known" | "family" | "guest") {
                return matches!(t.kind.as_str(), "known" | "family" | "guest");
            }
            return t.kind == old_kind;
        }
    }
    false
}

/// 余弦相似度纯函数：长度不等、空向量或范数为 0 时返回 0.0，不 panic。
fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    let denom = (na * nb).sqrt();
    if na <= 0.0 || nb <= 0.0 || !denom.is_finite() || denom <= 1e-12 {
        0.0
    } else {
        dot / denom
    }
}

/// 模板条目 → 归一化 Embedding（长度不足补零）。
fn entry_embedding(t: &TemplateEntry) -> Embedding {
    let mut v = [0f32; EMBED_DIM];
    let n = t.emb.len().min(EMBED_DIM);
    v[..n].copy_from_slice(&t.emb[..n]);
    Embedding(v).l2_normalized()
}

/// 生成该身份下未被占用的 variant 名。
fn unique_variant(used: &std::collections::HashSet<String>, i: usize) -> String {
    let mut n = used.len();
    loop {
        let v = format!("mark_{n}_{i}");
        if !used.contains(&v) {
            return v;
        }
        n += 1;
    }
}

/// 把模板文件字节级还原到改动前（原本不存在则删除新建文件）。
fn restore_template_bytes(path: &Path, raw_before: &Option<Vec<u8>>) -> Result<(), String> {
    match raw_before {
        Some(b) => fs::write(path, b).map_err(|e| format!("写回旧模板库失败：{e}")),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("清理新写入的模板库失败：{e}")),
        },
    }
}

pub fn validate_person_name(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err("称呼不能为空".into());
    }
    let n = t.chars().count();
    if n > 32 {
        return Err("称呼不能超过 32 个字符".into());
    }
    if t.chars().any(|c| c.is_control()) {
        return Err("称呼不能包含控制字符".into());
    }
    Ok(t.to_string())
}

fn cluster_config_of(cfg: &AppConfig) -> ClusterConfig {
    ClusterConfig {
        cluster_threshold: cfg.vision.thresholds.cluster,
        prompt_after_hits: cfg.vision.stranger.prompt_after_hits,
        hit_dedup_ms: (cfg.vision.stranger.hit_dedup_seconds as i64) * 1000,
    }
}

fn collect_cluster_embeddings(conn: &Connection, cluster_id: i64) -> Result<Vec<(Embedding, f32)>, String> {
    let mut out: Vec<(Embedding, f32)> = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT vec, quality FROM cluster_reps WHERE cluster_id=?1 ORDER BY quality DESC, idx ASC LIMIT ?2")
            .map_err(|e| format!("读取簇代表失败：{e}"))?;
        let rows = stmt
            .query_map(rusqlite::params![cluster_id, MAX_REPS as i64], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, f32>(1)?))
            })
            .map_err(|e| format!("读取簇代表失败：{e}"))?;
        for r in rows {
            let (b, q) = r.map_err(|e| format!("读取簇代表失败：{e}"))?;
            out.push((emb_blob_to_embedding(&b), if q.is_finite() { q } else { 0.5 }));
        }
    }
    if out.is_empty() {
        let mut stmt = conn
            .prepare("SELECT vec, quality FROM embeddings WHERE cluster_id=?1 ORDER BY quality DESC, id ASC LIMIT ?2")
            .map_err(|e| format!("读取出现记录失败：{e}"))?;
        let rows = stmt
            .query_map(rusqlite::params![cluster_id, MAX_REPS as i64], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, f32>(1)?))
            })
            .map_err(|e| format!("读取出现记录失败：{e}"))?;
        for r in rows {
            let (b, q) = r.map_err(|e| format!("读取出现记录失败：{e}"))?;
            out.push((emb_blob_to_embedding(&b), if q.is_finite() { q } else { 0.5 }));
        }
    }
    if out.is_empty() {
        if let Some(blob) = conn
            .query_row("SELECT centroid FROM clusters WHERE id=?1", rusqlite::params![cluster_id], |r| {
                r.get::<_, Vec<u8>>(0)
            })
            .optional()
            .map_err(|e| format!("读取簇质心失败：{e}"))?
        {
            out.push((emb_blob_to_embedding(&blob), 0.5));
        }
    }
    // 质量优先：quality 越大越好（非 finite 已在上面按 0.5 处理），同质量保留原顺序
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(out)
}

fn rollback_person(db: &Path, person_id: i64, kind: &str, name: Option<&str>) -> Result<(), String> {
    let conn = Connection::open(db).map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE persons SET kind=?1, name=?2 WHERE id=?3",
        rusqlite::params![kind, name, person_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn mark_person_impl(state: &AppState, req: &MarkPersonReq) -> Result<MarkResult, String> {
    let cfg = load_config_with_root(&state.config_path, Some(&state.root))?;
    let db = state.paths.vision_db();
    if !db.exists() {
        return Err("识别库不存在，尚未建立人物档案".into());
    }
    let action = req.action.trim().to_ascii_lowercase();

    // validate person + cluster before any write
    let meta: Option<(String, Option<String>)> = {
        let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("打开识别库失败：{e}"))?;
        conn.query_row(
            "SELECT p.kind, p.name FROM persons p JOIN clusters c ON c.person_id = p.id WHERE p.id=?1 AND c.id=?2",
            rusqlite::params![req.person_id, req.cluster_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(|e| format!("查询人物失败：{e}"))?
    };
    let Some((old_kind, old_name)) = meta else {
        return Err(format!(
            "未找到对应的人物或人物簇（person_id={}，cluster_id={}）",
            req.person_id, req.cluster_id
        ));
    };

    let mut index = StrangerIndex::open(&db, cluster_config_of(&cfg))?;

    match action.as_str() {
        "name" => {
            let kind_role = req.kind.as_deref().unwrap_or("guest").trim().to_ascii_lowercase();
            if !matches!(kind_role.as_str(), "owner" | "family" | "guest" | "known") {
                return Err(format!("不支持的人物类型：{}", req.kind.as_deref().unwrap_or("")));
            }
            let tpl_path = template_path(state, &cfg);
            // 先读旧模板文件：解析错误在任何写入之前失败，同时留作回滚备份（字节级还原）
            let mut file = load_template_file(&tpl_path)?;
            let raw_before = fs::read(&tpl_path).ok();

            // 身份 = (模板 kind, 称呼)：owner 沿用现有 owner 模板名，其余用输入姓名
            let is_owner = kind_role == "owner";
            let name = if is_owner {
                existing_owner_name(&file).unwrap_or_else(|| DEFAULT_OWNER_NAME.to_string())
            } else {
                validate_person_name(req.name.as_deref().unwrap_or(""))?
            };
            let tpl_kind = match kind_role.as_str() {
                "owner" => PersonKind::Owner,
                "family" => PersonKind::Family,
                "guest" => PersonKind::Guest,
                "known" => PersonKind::Known,
                _ => unreachable!("kind_role 已做白名单校验"),
            };
            let tpl_kind_str = tpl_kind.as_str().to_string();

            // collect representative embeddings before touching the DB（已按 quality 降序）
            let reps: Vec<(Embedding, f32)> = {
                let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(|e| format!("打开识别库失败：{e}"))?;
                let v = collect_cluster_embeddings(&conn, req.cluster_id)?;
                v.into_iter().take(MAX_REPS).collect()
            };
            if reps.is_empty() {
                return Err("该人物簇暂无可写入模板的人脸特征".into());
            }

            // 先清理该人归属的旧名/旧 kind 模板（同 (name, kind) 模板保留继续做去重增强），再统计去重基线
            file.templates.retain(|t| {
                !(template_belongs_to_person(t, req.person_id, Some(req.cluster_id), old_name.as_deref(), &old_kind)
                    && (t.name != name || t.kind != tpl_kind_str))
            });

            // 该身份已有模板（含 enroll 原始条目）：只追加，不删旧；余弦去重 + 每身份封顶
            let mut known_embs: Vec<Embedding> = Vec::new();
            let mut used_variants: std::collections::HashSet<String> = std::collections::HashSet::new();
            for t in &file.templates {
                if t.kind == tpl_kind_str && t.name == name {
                    known_embs.push(entry_embedding(t));
                    used_variants.insert(t.variant.clone());
                }
            }
            let mut total = known_embs.len();
            let mut capped = total >= TEMPLATE_CAP_PER_IDENTITY;

            index.name_person_as(req.person_id, &tpl_kind_str, &name)?;

            let mut added: Vec<TemplateEntry> = Vec::new();
            let mut skipped = 0u32;
            for (i, (emb, _q)) in reps.iter().enumerate() {
                if total >= TEMPLATE_CAP_PER_IDENTITY {
                    capped = true;
                    skipped += 1;
                    continue;
                }
                if known_embs.iter().any(|e| e.cosine(emb) >= TEMPLATE_DEDUP_COS) {
                    skipped += 1;
                    continue;
                }
                let entry = TemplateEntry {
                    name: name.clone(),
                    kind: tpl_kind_str.clone(),
                    variant: unique_variant(&used_variants, i),
                    emb: emb.0.to_vec(),
                    cluster_id: Some(req.cluster_id),
                    person_id: Some(req.person_id),
                    embedding_id: None,
                };
                used_variants.insert(entry.variant.clone());
                known_embs.push(emb.l2_normalized());
                file.templates.push(entry.clone());
                added.push(entry);
                total += 1;
            }
            let added_n = added.len() as u32;

            // 保存 + 回读验证：用「新追加的第一条」向量确认能命中该身份（无新增则无需验证）
            let probe: Option<Embedding> = added.first().map(entry_embedding);
            let write_res = save_template_file(&tpl_path, &file).and_then(|_| {
                let Some(probe) = &probe else { return Ok(()) };
                let saved = load_template_file(&tpl_path)?;
                let store = template_store_from_file(&saved)?;
                match store.best_match(probe) {
                    Some((n, k, _s)) if n == name && k == tpl_kind => Ok(()),
                    other => Err(format!(
                        "新模板写入后未能命中预期身份（期望 {:?}「{}」，实际：{:?}）",
                        tpl_kind,
                        name,
                        other.map(|x| x.0)
                    )),
                }
            });
            if let Err(e) = write_res {
                let file_msg = match restore_template_bytes(&tpl_path, &raw_before) {
                    Ok(()) => "已恢复模板库".to_string(),
                    Err(re) => format!("模板库恢复失败：{re}"),
                };
                let rb = rollback_person(&db, req.person_id, &old_kind, old_name.as_deref());
                let rb_msg = match rb {
                    Ok(()) => "已回滚人物标记".to_string(),
                    Err(re) => format!("回滚失败：{re}"),
                };
                return Err(format!("模板库写入失败：{e}（{file_msg}；{rb_msg}）"));
            }
            let mut message = format!(
                "{}「{name}」——之后{}认出（追加 {added_n} 条模板，去重/上限跳过 {skipped} 条，当前共 {total} 条）",
                if is_owner { "已标记为本人" } else { "已标记为" },
                if is_owner { "按本人" } else { "按名字" }
            );
            if capped {
                message.push_str(&format!("；已达上限 {TEMPLATE_CAP_PER_IDENTITY} 条"));
            }
            if let Err(e) = people::migrate_cluster_voice_rule_after_mark(state, req.cluster_id, &name, &tpl_kind_str) {
                eprintln!("mark_person: 迁移临时语音规则失败（不影响标记）: {e}");
            }
            Ok(MarkResult {
                ok: true,
                action,
                person_id: req.person_id,
                cluster_id: Some(req.cluster_id),
                new_cluster_id: None,
                new_person_id: None,
                message,
                name: Some(name),
                templates_added: added_n,
                templates_total: total as u32,
                templates_skipped: skipped,
                templates_capped: capped,
            })
        }
        "ignore" | "block" => {
            // 先清理该人归属的识别模板并写盘，再改 DB kind；DB 失败则恢复模板原始字节
            let tpl_path = template_path(state, &cfg);
            let mut file = load_template_file(&tpl_path)?;
            let raw_before = fs::read(&tpl_path).ok();
            let before_len = file.templates.len();
            file.templates.retain(|t| {
                !template_belongs_to_person(t, req.person_id, Some(req.cluster_id), old_name.as_deref(), &old_kind)
            });
            let removed = before_len - file.templates.len();
            if removed > 0 || raw_before.is_some() {
                if let Err(e) = save_template_file(&tpl_path, &file) {
                    let _ = restore_template_bytes(&tpl_path, &raw_before);
                    return Err(format!("清理识别模板写入失败：{e}"));
                }
            }
            let db_res = if action == "ignore" { index.ignore_person(req.person_id) } else { index.block_person(req.person_id) };
            if let Err(e) = db_res {
                let _ = restore_template_bytes(&tpl_path, &raw_before);
                return Err(format!("更新人物状态失败（已恢复模板库）：{e}"));
            }
            let message = if action == "ignore" {
                format!("已忽略，不再提醒这个人物（清理 {removed} 条识别模板）")
            } else {
                format!("已拉黑，出现时会重点提醒（清理 {removed} 条识别模板）")
            };
            Ok(MarkResult {
                ok: true,
                action,
                person_id: req.person_id,
                cluster_id: Some(req.cluster_id),
                new_cluster_id: None,
                new_person_id: None,
                name: old_name,
                message,
                templates_added: 0,
                templates_total: file.templates.len() as u32,
                templates_skipped: removed as u32,
                templates_capped: false,
            })
        }
        "restore" => {
            if old_kind != "ignored" && old_kind != "blocked" {
                return Err(format!("当前人物状态为 {old_kind}，无需恢复（仅已忽略/已拉黑人物可恢复为待辨认）"));
            }
            let tpl_path = template_path(state, &cfg);
            let mut file = load_template_file(&tpl_path)?;
            let raw_before = fs::read(&tpl_path).ok();
            let before_len = file.templates.len();
            file.templates.retain(|t| {
                !template_belongs_to_person(t, req.person_id, Some(req.cluster_id), old_name.as_deref(), &old_kind)
            });
            let removed = before_len - file.templates.len();
            if removed > 0 {
                if let Err(e) = save_template_file(&tpl_path, &file) {
                    let _ = restore_template_bytes(&tpl_path, &raw_before);
                    return Err(format!("恢复前清理旧名识别模板写入失败：{e}"));
                }
            }
            if let Err(e) = index.restore_person(req.person_id) {
                let _ = restore_template_bytes(&tpl_path, &raw_before);
                return Err(format!("恢复人物到待辨认失败：{e}"));
            }
            Ok(MarkResult {
                ok: true,
                action,
                person_id: req.person_id,
                cluster_id: Some(req.cluster_id),
                new_cluster_id: None,
                new_person_id: None,
                name: None,
                message: format!("已恢复为待辨认（清理 {removed} 条旧名识别模板），之后按陌生人处理"),
                templates_added: 0,
                templates_total: file.templates.len() as u32,
                templates_skipped: removed as u32,
                templates_capped: false,
            })
        }
        "split" => {
            let emb_id = req.embedding_id.ok_or_else(|| "拆分需要指定一条出现记录（embedding_id）".to_string())?;
            let belongs: Option<(i64, Option<i64>, Vec<u8>)> = {
                let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(|e| format!("打开识别库失败：{e}"))?;
                conn.query_row(
                    "SELECT person_id, cluster_id, vec FROM embeddings WHERE id=?1",
                    rusqlite::params![emb_id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Vec<u8>>(2)?)),
                )
                .optional()
                .map_err(|e| format!("查询出现记录失败：{e}"))?
            };
            let Some((emb_pid, emb_cid, vec_blob)) = belongs else {
                return Err(format!("未找到出现记录（embedding_id={emb_id}）"));
            };
            if emb_pid != req.person_id || emb_cid != Some(req.cluster_id) {
                return Err("该出现记录不属于选定的人物簇".into());
            }
            let split_vec = emb_blob_to_embedding(&vec_blob);
            let tpl_path = template_path(state, &cfg);
            let mut file = load_template_file(&tpl_path)?;
            let raw_before = fs::read(&tpl_path).ok();
            let before_len = file.templates.len();
            file.templates.retain(|t| {
                let by_id = t.embedding_id == Some(emb_id);
                let by_vec = template_belongs_to_person(t, req.person_id, Some(req.cluster_id), old_name.as_deref(), &old_kind)
                    && cosine_similarity(&t.emb, &split_vec.0) >= 0.9995;
                !(by_id || by_vec)
            });
            let removed = before_len - file.templates.len();
            if removed > 0 {
                if let Err(e) = save_template_file(&tpl_path, &file) {
                    let _ = restore_template_bytes(&tpl_path, &raw_before);
                    return Err(format!("拆分前清理匹配识别模板失败：{e}"));
                }
            }
            let new_cid = match index.split(emb_id) {
                Ok(c) => c,
                Err(e) => {
                    let _ = restore_template_bytes(&tpl_path, &raw_before);
                    return Err(format!("拆分人物簇失败（已恢复模板库）：{e}"));
                }
            };
            let new_pid: Option<i64> = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .ok()
                .and_then(|c| {
                    c.query_row("SELECT person_id FROM clusters WHERE id=?1", rusqlite::params![new_cid], |r| {
                        r.get::<_, i64>(0)
                    })
                    .optional()
                    .ok()
                    .flatten()
                });
            Ok(MarkResult {
                ok: true,
                action,
                person_id: req.person_id,
                cluster_id: Some(req.cluster_id),
                new_cluster_id: Some(new_cid),
                new_person_id: new_pid,
                name: old_name,
                message: format!("已把最近一次出现拆分为新人物簇 #{new_cid}"),
                templates_added: 0,
                templates_total: 0,
                templates_skipped: 0,
                templates_capped: false,
            })
        }
        other => Err(format!("不支持的操作：{other}（可用：name / ignore / block / restore / split）")),
    }
}

// ---------------------------------------------------------------- settings

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeComSettings {
    pub webhook_masked: String,
    pub webhook_set: bool,
    pub send_video: bool,
    pub events: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookSettings {
    pub url_masked: String,
    pub url_set: bool,
    pub events: bool,
    pub digest: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WxPusherSettings {
    pub app_token_masked: String,
    pub app_token_set: bool,
    pub uid: String,
    pub events: bool,
    pub digest: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerChanSettings {
    pub sendkey_masked: String,
    pub sendkey_set: bool,
    pub events: bool,
    pub digest: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifySettings {
    pub channel: String,
    pub channels: Vec<String>,
    pub wecom_bot: WeComSettings,
    pub webhook: WebhookSettings,
    pub wxpusher: WxPusherSettings,
    pub serverchan: ServerChanSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraSettings {
    pub index: u32,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotSettings {
    pub keep_days: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageSettings {
    pub max_total_gb: f64,
    pub auto_clean: bool,
    pub min_free_gb: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordSettings {
    pub pre_roll_seconds: u32,
    pub max_seconds: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisionSettings {
    pub low_light_enabled: bool,
    pub threshold_high: f64,
    pub threshold_low: f64,
    pub threshold_cluster: f64,
    pub prompt_after_hits: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceSettings {
    pub enabled: bool,
    pub text: String,
    pub cooldown_seconds: u32,
    pub volume: f64,
    pub volume_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatSettings {
    pub url_masked: String,
    pub url_set: bool,
    pub interval_minutes: u32,
    /// F7-B2：本机监控的存活由 agent 心跳文件反映（常量 true，保留字段给前端卡片）
    pub local_active: bool,
    pub last_ping_ok: Option<bool>,
    /// 最近一次真实外部心跳时间，格式 `YYYY-MM-DDTHH:MM:SSZ`（UTC ISO-8601）
    pub last_ping_at: Option<String>,
    pub last_ping_error: Option<String>,
}

/// `<root>/var/state/heartbeat_last.json`（rw-aux heartbeat 写入）。
#[derive(Debug, Clone, Deserialize, Default)]
pub struct HeartbeatLast {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub at_ms: i64,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub error: Option<String>,
}

/// 读最近一次外部心跳记录；缺失 / 损坏 → None。
pub fn read_heartbeat_last(root: &Path) -> Option<HeartbeatLast> {
    let path = root.join("var").join("state").join("heartbeat_last.json");
    let txt = fs::read_to_string(path).ok()?;
    serde_json::from_str::<HeartbeatLast>(&txt).ok()
}

/// 显式关闭外部心跳后删除 `var/state/heartbeat_last.json` 占位，设置页不再显示旧上报结果。
/// 只删这一个占位文件；绝不触碰 `data/identity`、`templates.json`、人物样本/头像引用照片。
pub fn clear_heartbeat_last_placeholder(root: &Path) -> bool {
    let path = root.join("var").join("state").join("heartbeat_last.json");
    fs::remove_file(&path).is_ok()
}

/// 判断本次 patch 是否把 `monitor.heartbeat_url` 显式清空（关闭外部心跳）。
fn patch_clears_heartbeat_url<P: AsRef<str>>(updates: &[(Vec<P>, Value)]) -> bool {
    updates.iter().any(|(p, v)| {
        p.len() == 2
            && p[0].as_ref() == "monitor"
            && p[1].as_ref() == "heartbeat_url"
            && v.as_str().map(str::trim).map(str::is_empty).unwrap_or(false)
    })
}

/// 把 Unix 毫秒转成 UTC ISO-8601 `YYYY-MM-DDTHH:MM:SSZ`。
pub fn format_utc_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    // Howard Hinnant civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// 密钥类（app_token / sendkey）掩码：只留 `***` + 字符数，绝不回显原文。
pub fn mask_secret(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    format!("***（{} 字符）", t.chars().count())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiSettings {
    pub onboarded: bool,
}

/// 读取 `ui.onboarded`（main config + config.local 深合并；缺省 false）。
pub fn read_ui_onboarded(state: &AppState) -> bool {
    let mut onb = false;
    if let Ok(doc) = rw_core::config::read_yaml_doc(&state.config_path) {
        onb = y_bool(doc.get("ui"), "onboarded", false);
    }
    let local = state.root.join(rw_core::config::LOCAL_NAME);
    if local.is_file() {
        if let Ok(txt) = fs::read_to_string(&local) {
            if let Ok(v) = serde_yaml::from_str::<Value>(&txt) {
                if let Some(b) = v.get("ui").and_then(|u| u.get("onboarded")).and_then(|b| b.as_bool()) {
                    onb = b;
                }
            }
        }
    }
    onb
}

/// 读取 `ui.<key>`（main config + config.local 深合并；缺省 None）。
pub fn read_ui_bool(state: &AppState, key: &str) -> Option<bool> {
    let mut val = None;
    if let Ok(doc) = rw_core::config::read_yaml_doc(&state.config_path) {
        val = doc.get("ui").and_then(|u| u.get(key)).and_then(|b| b.as_bool());
    }
    let local = local_config_path(state);
    if local.is_file() {
        if let Ok(txt) = fs::read_to_string(&local) {
            if let Ok(v) = serde_yaml::from_str::<Value>(&txt) {
                if let Some(b) = v.get("ui").and_then(|u| u.get(key)).and_then(|b| b.as_bool()) {
                    val = Some(b);
                }
            }
        }
    }
    val
}

/// `ui.autostart_initialized`：是否已经处理过「首次运行默认开启自启」（缺省 false）。
pub fn read_ui_autostart_initialized(state: &AppState) -> bool {
    read_ui_bool(state, "autostart_initialized").unwrap_or(false)
}

fn local_config_path(state: &AppState) -> PathBuf {
    state
        .config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(rw_core::config::LOCAL_NAME)
}

/// 只往 `config.local.yaml` 写一个 YAML 叶子键（保留其它键；先写 tmp 再 rename）。
pub fn write_local_yaml_leaf(state: &AppState, path: &[&str], leaf: Value) -> Result<(), String> {
    rw_core::config::update_local_config(&state.config_path, |doc| {
        set_yaml_leaf(doc, path, leaf)?;
        Ok(())
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaskedSettings {
    pub root: String,
    pub config_path: String,
    pub config_loaded: bool,
    pub config_error: Option<String>,
    pub version: String,
    pub notify: NotifySettings,
    pub camera: CameraSettings,
    pub snapshot: SnapshotSettings,
    pub storage: StorageSettings,
    pub record: RecordSettings,
    pub vision: VisionSettings,
    pub voice: VoiceSettings,
    pub heartbeat: HeartbeatSettings,
    pub ui: UiSettings,
    pub update_enabled: bool,
}

/// 掩码 URL：保留 scheme://host 与键名，路径段与查询值一律替换为 ***。
pub fn mask_url(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let (scheme, rest) = match t.find("://") {
        Some(i) => (&t[..i], &t[i + 3..]),
        None => ("", t),
    };
    let mut out = String::new();
    if !scheme.is_empty() {
        out.push_str(scheme);
        out.push_str("://");
    }
    let before_frag = rest.split('#').next().unwrap_or(rest);
    let (authority_and_path, query) = before_frag.split_once('?').unwrap_or((before_frag, ""));
    let (authority, path) = authority_and_path.split_once('/').unwrap_or((authority_and_path, ""));
    if let Some((userinfo, host)) = authority.rsplit_once('@') {
        let masked_user = match userinfo.split_once(':') {
            Some((u, _)) => format!("{u}:***"),
            None => "***".to_string(),
        };
        out.push_str(&masked_user);
        out.push('@');
        out.push_str(host);
    } else {
        out.push_str(authority);
    }
    if !path.is_empty() {
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            let _ = seg;
            out.push_str("/***");
        }
    }
    if !query.is_empty() {
        out.push('?');
        let masked: Vec<String> = query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((k, _)) if !k.is_empty() => format!("{k}=***"),
                _ => "***".to_string(),
            })
            .collect();
        out.push_str(&masked.join("&"));
    }
    out
}

/// 摄像头源预览：脱敏 userinfo 密码与 query 中的敏感参数。
pub fn mask_camera_source(raw: &str) -> String {
    rw_core::redact::redact_url(raw.trim())
}

fn y_val<'a>(sec: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    sec.and_then(|m| m.get(key))
}

fn y_u64(sec: Option<&Value>, key: &str, default: u64) -> u64 {
    match y_val(sec, key) {
        Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_i64().filter(|i| *i >= 0).map(|i| i as u64)).unwrap_or(default),
        _ => default,
    }
}

fn y_f64(sec: Option<&Value>, key: &str, default: f64) -> f64 {
    match y_val(sec, key) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        _ => default,
    }
}

fn y_bool(sec: Option<&Value>, key: &str, default: bool) -> bool {
    match y_val(sec, key) {
        Some(Value::Bool(b)) => *b,
        _ => default,
    }
}

fn y_str<'a>(sec: Option<&'a Value>, key: &str, default: &'a str) -> &'a str {
    match y_val(sec, key) {
        Some(Value::String(s)) => s.as_str(),
        _ => default,
    }
}

pub fn get_settings_impl(state: &AppState) -> Result<MaskedSettings, String> {
    let cfg = load_config_with_root(&state.config_path, Some(&state.root))?;
    let channels = rw_core::config::effective_channels(&cfg.notify);
    let webhook = cfg.notify.wecom_bot.webhook.trim().to_string();
    let wh_url = cfg.notify.webhook.url.trim().to_string();
    let wx_token = cfg.notify.wxpusher.app_token.trim().to_string();
    let wx_uid = cfg.notify.wxpusher.uid.trim().to_string();
    let sc_sendkey = cfg.notify.serverchan.sendkey.trim().to_string();
    let hb_url = cfg.monitor.heartbeat_url.trim().to_string();
    // 外部心跳未配置（显式关闭）时不回显历史上报占位，设置页如实显示「已关闭」
    let hb_last = if hb_url.is_empty() { None } else { read_heartbeat_last(&state.root) };
    let cam_source = y_str(cfg.camera.as_ref(), "source", "").trim().to_string();
    let cam_source = if cam_source.is_empty() || cam_source == "null" {
        None
    } else {
        Some(mask_camera_source(&cam_source))
    };
    Ok(MaskedSettings {
        root: state.root.to_string_lossy().replace('\\', "/"),
        config_path: state.config_path.to_string_lossy().replace('\\', "/"),
        config_loaded: true,
        config_error: None,
        version: state.version.clone(),
        update_enabled: auto_update_check_enabled(&cfg),
        notify: NotifySettings {
            channel: if cfg.notify.channel.trim().is_empty() { "none".into() } else { cfg.notify.channel.trim().to_string() },
            channels,
            wecom_bot: WeComSettings {
                webhook_masked: rw_core::redact::redact_wecom_webhook(&webhook),
                webhook_set: !webhook.is_empty(),
                send_video: cfg.notify.wecom_bot.send_video,
                events: cfg.notify.wecom_bot.events,
            },
            webhook: WebhookSettings {
                url_masked: mask_url(&wh_url),
                url_set: !wh_url.is_empty(),
                events: cfg.notify.webhook.events,
                digest: cfg.notify.webhook.digest,
            },
            wxpusher: WxPusherSettings {
                app_token_masked: mask_secret(&wx_token),
                app_token_set: !wx_token.is_empty(),
                uid: wx_uid,
                events: cfg.notify.wxpusher.events,
                digest: cfg.notify.wxpusher.digest,
            },
            serverchan: ServerChanSettings {
                sendkey_masked: mask_secret(&sc_sendkey),
                sendkey_set: !sc_sendkey.is_empty(),
                events: cfg.notify.serverchan.events,
                digest: cfg.notify.serverchan.digest,
            },
        },
        camera: CameraSettings { index: y_u64(cfg.camera.as_ref(), "index", 0) as u32, source: cam_source },
        snapshot: SnapshotSettings { keep_days: y_u64(cfg.snapshot.as_ref(), "keep_days", 30) as u32 },
        storage: StorageSettings { max_total_gb: cfg.storage.max_total_gb, auto_clean: cfg.storage.auto_clean, min_free_gb: cfg.storage.min_free_gb },
        record: RecordSettings {
            pre_roll_seconds: y_u64(cfg.record.as_ref(), "pre_roll_seconds", 8) as u32,
            max_seconds: y_u64(cfg.record.as_ref(), "max_seconds", 300) as u32,
        },
        vision: VisionSettings {
            low_light_enabled: cfg.vision.low_light.enabled,
            threshold_high: cfg.vision.thresholds.high as f64,
            threshold_low: cfg.vision.thresholds.low as f64,
            threshold_cluster: cfg.vision.thresholds.cluster as f64,
            prompt_after_hits: cfg.vision.stranger.prompt_after_hits,
        },
        voice: VoiceSettings {
            enabled: y_bool(cfg.voice.as_ref(), "enabled", true),
            text: y_str(cfg.voice.as_ref(), "text", "您已进入监控区域，请注意").to_string(),
            cooldown_seconds: y_u64(cfg.voice.as_ref(), "cooldown_seconds", 60) as u32,
            volume: y_f64(cfg.voice.as_ref(), "volume", 1.0).clamp(0.0, 1.0),
            volume_mode: y_str(cfg.voice.as_ref(), "volume_mode", "off").to_string(),
        },
        heartbeat: HeartbeatSettings {
            url_masked: mask_url(&hb_url),
            url_set: !hb_url.is_empty(),
            interval_minutes: y_u64(cfg.heartbeat.as_ref(), "interval_minutes", 30) as u32,
            local_active: true,
            last_ping_ok: hb_last.as_ref().map(|h| h.ok),
            last_ping_at: hb_last.as_ref().map(|h| format_utc_ms(h.at_ms)),
            last_ping_error: hb_last.as_ref().and_then(|h| h.error.clone()),
        },
        ui: UiSettings { onboarded: read_ui_onboarded(state) },
    })
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct SettingsPatch {
    pub notify_wecom_webhook: Option<String>,
    pub notify_wecom_send_video: Option<bool>,
    pub notify_wecom_events: Option<bool>,
    pub notify_channel: Option<String>,
    // F7-B2 多渠道通知
    pub notify_channels: Option<Vec<String>>,
    pub notify_webhook_url: Option<String>,
    pub notify_webhook_events: Option<bool>,
    pub notify_webhook_digest: Option<bool>,
    pub notify_wxpusher_app_token: Option<String>,
    pub notify_wxpusher_uid: Option<String>,
    pub notify_wxpusher_events: Option<bool>,
    pub notify_wxpusher_digest: Option<bool>,
    pub notify_serverchan_sendkey: Option<String>,
    pub notify_serverchan_events: Option<bool>,
    pub notify_serverchan_digest: Option<bool>,
    pub camera_index: Option<u32>,
    pub camera_source: Option<String>,
    pub snapshot_keep_days: Option<u32>,
    pub storage_max_total_gb: Option<f64>,
    pub storage_auto_clean: Option<bool>,
    pub storage_min_free_gb: Option<f64>,
    pub record_pre_roll_seconds: Option<u32>,
    pub record_max_seconds: Option<u32>,
    pub vision_low_light_enabled: Option<bool>,
    pub vision_threshold_high: Option<f64>,
    pub vision_threshold_low: Option<f64>,
    pub vision_threshold_cluster: Option<f64>,
    pub vision_prompt_after_hits: Option<u32>,
    pub voice_enabled: Option<bool>,
    pub voice_text: Option<String>,
    pub voice_cooldown_seconds: Option<u32>,
    pub voice_volume: Option<f64>,
    pub voice_volume_mode: Option<String>,
    pub heartbeat_interval_minutes: Option<u32>,
    pub monitor_heartbeat_url: Option<String>,
    pub ui_onboarded: Option<bool>,
}

fn set_yaml_leaf(root: &mut Value, path: &[&str], leaf: Value) -> Result<(), String> {
    if path.is_empty() {
        return Err("配置键不能为空".into());
    }
    if !root.is_mapping() {
        *root = Value::Mapping(serde_yaml::Mapping::new());
    }
    let map = root.as_mapping_mut().ok_or("配置根节点不是映射")?;
    let key = Value::String(path[0].to_string());
    if path.len() == 1 {
        map.insert(key, leaf);
        return Ok(());
    }
    let entry = map.entry(key).or_insert_with(|| Value::Mapping(serde_yaml::Mapping::new()));
    set_yaml_leaf(entry, &path[1..], leaf)
}

fn is_credential_placeholder(s: &str) -> bool {
    let t = s.trim();
    t.is_empty() || t.contains("***")
}

fn validate_http_url(t: &str, what: &str, max_len: usize) -> Result<(), String> {
    if t.chars().count() > max_len {
        return Err(format!("{what}过长（最多 {max_len} 字符）"));
    }
    if t.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("{what}不能包含空白或控制字符"));
    }
    if !(t.starts_with("http://") || t.starts_with("https://")) {
        return Err(format!("{what}需以 http:// 或 https:// 开头"));
    }
    Ok(())
}

/// 令牌类凭据（app_token / sendkey）：不能含空白或控制字符。
fn validate_secret_like(t: &str, what: &str, max_len: usize) -> Result<(), String> {
    if t.is_empty() {
        return Err(format!("{what}不能为空"));
    }
    if t.chars().count() > max_len {
        return Err(format!("{what}过长（最多 {max_len} 字符）"));
    }
    if t.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!("{what}不能包含空白或控制字符"));
    }
    Ok(())
}

fn build_patch_updates(patch: &SettingsPatch) -> Result<Vec<(Vec<&'static str>, Value)>, String> {
    let mut out: Vec<(Vec<&'static str>, Value)> = Vec::new();
    if let Some(v) = &patch.notify_wecom_webhook {
        if !is_credential_placeholder(v) {
            let t = v.trim();
            validate_http_url(t, "企业微信 webhook", 2048)?;
            out.push((vec!["notify", "wecom_bot", "webhook"], Value::String(t.to_string())));
        }
    }
    if let Some(v) = patch.notify_wecom_send_video {
        out.push((vec!["notify", "wecom_bot", "send_video"], Value::Bool(v)));
    }
    if let Some(v) = patch.notify_wecom_events {
        out.push((vec!["notify", "wecom_bot", "events"], Value::Bool(v)));
    }
    if let Some(v) = &patch.notify_channels {
        let mut list: Vec<String> = Vec::new();
        for item in v {
            let t = item.trim().to_ascii_lowercase();
            if !matches!(t.as_str(), "wecom_bot" | "webhook" | "wxpusher" | "serverchan") {
                return Err(format!("不支持的推送渠道：{t}"));
            }
            if !list.contains(&t) {
                list.push(t);
            }
        }
        let first = list.first().cloned().unwrap_or_else(|| "none".to_string());
        out.push((vec!["notify", "channels"], Value::Sequence(list.into_iter().map(Value::String).collect())));
        out.push((vec!["notify", "channel"], Value::String(first)));
    } else if let Some(v) = &patch.notify_channel {
        let t = v.trim().to_ascii_lowercase();
        if !matches!(t.as_str(), "wecom_bot" | "webhook" | "wxpusher" | "serverchan" | "none") {
            return Err(format!("不支持的推送渠道：{t}"));
        }
        out.push((vec!["notify", "channel"], Value::String(t)));
        // 旧单渠道字段：清掉 channels，让 effective_channels 回退到 channel
        out.push((vec!["notify", "channels"], Value::Null));
    }
    if let Some(v) = &patch.notify_webhook_url {
        if !is_credential_placeholder(v) {
            let t = v.trim();
            validate_http_url(t, "Webhook 地址", 2048)?;
            out.push((vec!["notify", "webhook", "url"], Value::String(t.to_string())));
        }
    }
    if let Some(v) = patch.notify_webhook_events {
        out.push((vec!["notify", "webhook", "events"], Value::Bool(v)));
    }
    if let Some(v) = patch.notify_webhook_digest {
        out.push((vec!["notify", "webhook", "digest"], Value::Bool(v)));
    }
    if let Some(v) = &patch.notify_wxpusher_app_token {
        if !is_credential_placeholder(v) {
            let t = v.trim();
            validate_secret_like(t, "WxPusher app_token", 512)?;
            out.push((vec!["notify", "wxpusher", "app_token"], Value::String(t.to_string())));
        }
    }
    if let Some(v) = &patch.notify_wxpusher_uid {
        let t = v.trim();
        if t.chars().count() > 256 || t.chars().any(|c| c.is_control()) {
            return Err("WxPusher uid 不合法（最多 256 字符且不能含控制字符）".into());
        }
        out.push((vec!["notify", "wxpusher", "uid"], Value::String(t.to_string())));
    }
    if let Some(v) = patch.notify_wxpusher_events {
        out.push((vec!["notify", "wxpusher", "events"], Value::Bool(v)));
    }
    if let Some(v) = patch.notify_wxpusher_digest {
        out.push((vec!["notify", "wxpusher", "digest"], Value::Bool(v)));
    }
    if let Some(v) = &patch.notify_serverchan_sendkey {
        if !is_credential_placeholder(v) {
            let t = v.trim();
            validate_secret_like(t, "Server酱 sendkey", 512)?;
            out.push((vec!["notify", "serverchan", "sendkey"], Value::String(t.to_string())));
        }
    }
    if let Some(v) = patch.notify_serverchan_events {
        out.push((vec!["notify", "serverchan", "events"], Value::Bool(v)));
    }
    if let Some(v) = patch.notify_serverchan_digest {
        out.push((vec!["notify", "serverchan", "digest"], Value::Bool(v)));
    }
    if let Some(v) = patch.camera_index {
        if v > 64 {
            return Err("摄像头编号需在 0–64 之间".into());
        }
        out.push((vec!["camera", "index"], Value::from(v)));
    }
    if let Some(v) = &patch.camera_source {
        let t = v.trim();
        if t.contains("***") {
            return Err("摄像头地址包含掩码 ***，请粘贴完整地址（含完整密码）后再保存".into());
        }
        if t.chars().count() > 1024 || t.chars().any(|c| c.is_control()) {
            return Err("摄像头地址不合法（最多 1024 字符且不能含控制字符）".into());
        }
        let leaf = if t.is_empty() { Value::Null } else { Value::String(t.to_string()) };
        out.push((vec!["camera", "source"], leaf));
    }
    if let Some(v) = patch.snapshot_keep_days {
        if !(1..=365).contains(&v) {
            return Err("抓拍保留天数需在 1–365 之间".into());
        }
        out.push((vec!["snapshot", "keep_days"], Value::from(v)));
    }
    if let Some(v) = patch.storage_max_total_gb {
        if !v.is_finite() || !(1.0..=1000.0).contains(&v) {
            return Err("容量上限需在 1–1000 GB 之间".into());
        }
        out.push((vec!["storage", "max_total_gb"], serde_yaml::to_value(v).map_err(|e| e.to_string())?));
    }
    if let Some(v) = patch.storage_auto_clean {
        out.push((vec!["storage", "auto_clean"], Value::Bool(v)));
    }
    if let Some(v) = patch.storage_min_free_gb {
        if !v.is_finite() || !(0.0..=1000.0).contains(&v) {
            return Err("最低空闲容量需在 0–1000 GB 之间".into());
        }
        out.push((vec!["storage", "min_free_gb"], serde_yaml::to_value(v).map_err(|e| e.to_string())?));
    }
    if let Some(v) = patch.record_pre_roll_seconds {
        if v > 30 {
            return Err("预录秒数需在 0–30 之间".into());
        }
        out.push((vec!["record", "pre_roll_seconds"], Value::from(v)));
    }
    if let Some(v) = patch.record_max_seconds {
        if !(10..=600).contains(&v) {
            return Err("单段最长录像需在 10–600 秒之间".into());
        }
        out.push((vec!["record", "max_seconds"], Value::from(v)));
    }
    if let Some(v) = patch.vision_low_light_enabled {
        out.push((vec!["vision", "low_light", "enabled"], Value::Bool(v)));
    }
    if let Some(v) = patch.vision_threshold_high {
        if !v.is_finite() || !(0.01..=0.99).contains(&v) {
            return Err("高阈值需在 0.01–0.99 之间".into());
        }
        out.push((vec!["vision", "thresholds", "high"], serde_yaml::to_value(v).map_err(|e| e.to_string())?));
    }
    if let Some(v) = patch.vision_threshold_low {
        if !v.is_finite() || !(0.01..=0.99).contains(&v) {
            return Err("低阈值需在 0.01–0.99 之间".into());
        }
        out.push((vec!["vision", "thresholds", "low"], serde_yaml::to_value(v).map_err(|e| e.to_string())?));
    }
    if let Some(v) = patch.vision_threshold_cluster {
        if !v.is_finite() || !(0.01..=0.99).contains(&v) {
            return Err("聚类阈值需在 0.01–0.99 之间".into());
        }
        out.push((vec!["vision", "thresholds", "cluster"], serde_yaml::to_value(v).map_err(|e| e.to_string())?));
    }
    if let Some(v) = patch.vision_prompt_after_hits {
        if !(1..=20).contains(&v) {
            return Err("陌生人提醒次数需在 1–20 之间".into());
        }
        out.push((vec!["vision", "stranger", "prompt_after_hits"], Value::from(v)));
    }
    if let Some(v) = patch.voice_enabled {
        out.push((vec!["voice", "enabled"], Value::Bool(v)));
    }
    if let Some(v) = &patch.voice_text {
        let t = v.trim();
        let n = t.chars().count();
        if n == 0 || n > 200 {
            return Err("播报文案需为 1–200 个字符".into());
        }
        if t.chars().any(|c| c.is_control()) {
            return Err("播报文案不能包含控制字符".into());
        }
        out.push((vec!["voice", "text"], Value::String(t.to_string())));
    }
    if let Some(v) = patch.voice_cooldown_seconds {
        if v > 600 {
            return Err("播报冷却需在 0–600 秒之间".into());
        }
        out.push((vec!["voice", "cooldown_seconds"], Value::from(v)));
    }
    if let Some(v) = patch.voice_volume {
        if !v.is_finite() || !(0.0..=1.0).contains(&v) {
            return Err("播报音量需在 0–1 之间".into());
        }
        out.push((vec!["voice", "volume"], serde_yaml::to_value(v).map_err(|e| e.to_string())?));
    }
    if let Some(v) = &patch.voice_volume_mode {
        let t = v.trim().to_ascii_lowercase();
        if !matches!(t.as_str(), "off" | "session" | "master") {
            return Err("音量模式只能是 off / session / master".into());
        }
        out.push((vec!["voice", "volume_mode"], Value::String(t)));
    }
    if let Some(v) = patch.heartbeat_interval_minutes {
        if !(1..=1440).contains(&v) {
            return Err("心跳间隔需在 1–1440 分钟之间".into());
        }
        out.push((vec!["heartbeat", "interval_minutes"], Value::from(v)));
    }
    if let Some(v) = &patch.monitor_heartbeat_url {
        let t = v.trim();
        if t.is_empty() {
            // 显式清除：空串 = 关闭外部心跳（不再当作 placeholder 跳过）
            out.push((vec!["monitor", "heartbeat_url"], Value::String(String::new())));
        } else if !is_credential_placeholder(v) {
            validate_http_url(t, "心跳 URL", 1024)?;
            out.push((vec!["monitor", "heartbeat_url"], Value::String(t.to_string())));
        }
    }
    if let Some(v) = patch.ui_onboarded {
        out.push((vec!["ui", "onboarded"], Value::Bool(v)));
    }
    Ok(out)
}

/// 只把 patch 里出现且合法的键深合并进 `<root>/config.local.yaml`（最小增量），
/// 写前做全量配置校验、写后重新加载核验；任何失败不留下改动。
pub fn save_settings_impl(state: &AppState, patch: &SettingsPatch) -> Result<MaskedSettings, String> {
    let updates = build_patch_updates(patch)?;
    if updates.is_empty() {
        return get_settings_impl(state);
    }
    if !state.config_path.is_file() {
        return Err(format!("未找到主配置文件：{}", state.config_path.display()));
    }
    let main_doc = rw_core::config::read_yaml_doc(&state.config_path)?;
    let clears_heartbeat = patch_clears_heartbeat_url(&updates);
    let (prev_doc, written_doc) = rw_core::config::update_local_config(&state.config_path, |cur| {
        let prev_doc = cur.clone();
        let mut new_local = if cur.is_null() { Value::Mapping(serde_yaml::Mapping::new()) } else { cur.clone() };
        for (path, leaf) in &updates {
            set_yaml_leaf(&mut new_local, path, leaf.clone())?;
        }
        // full candidate validation before touching disk（锁内基于最新树校验）
        let mut cand = serde_yaml::to_value(AppConfig::default()).map_err(|e| format!("默认配置序列化失败：{e}"))?;
        rw_core::config::merge_in_place(&mut cand, main_doc.clone());
        rw_core::config::merge_in_place(&mut cand, new_local.clone());
        rw_core::config::normalize_paths_yaml(&mut cand, &state.root);
        let parsed: AppConfig = serde_yaml::from_value(cand).map_err(|e| format!("配置校验失败：{e}"))?;
        if parsed.vision.thresholds.low > parsed.vision.thresholds.high {
            return Err("阈值不合法：低阈值不能大于高阈值".into());
        }
        *cur = new_local.clone();
        Ok((prev_doc, new_local))
    })?;
    if let Err(e) = load_config_with_root(&state.config_path, Some(&state.root)) {
        // 仅当磁盘仍是本次写入内容才恢复，绝不用陈旧备份覆盖并发新写。
        let _ = rw_core::config::update_local_config(&state.config_path, |cur| {
            if *cur == written_doc {
                *cur = prev_doc;
            }
            Ok(())
        });
        return Err(format!("配置写入后校验失败，已条件恢复原配置：{e}"));
    }
    if clears_heartbeat {
        // 显式关闭外部心跳：删除上次上报占位，设置页如实显示「已关闭」
        let _ = clear_heartbeat_last_placeholder(&state.root);
    }
    get_settings_impl(state)
}

// ---------------------------------------------------------------- tools & control

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn resolve_tool(state: &AppState, exe_name: &str) -> Option<PathBuf> {
    let same = state.tool_dir.join(exe_name);
    if same.is_file() {
        return Some(same);
    }
    let parent = state.tool_dir.parent()?;
    let rel = parent.join("release").join(exe_name);
    if rel.is_file() {
        return Some(rel);
    }
    None
}

pub fn run_tool(exe: &Path, args: &[String], timeout: Duration) -> Result<ToolOutput, String> {
    // 输出写入临时文件而不是管道：Windows 下 detached 孙进程会继承父进程的管道写端，
    // 一旦子进程退出后还持有管道，`wait_with_output()` 会永久等不到 EOF（向导卡「处理中…」根因）。
    // 文件重定向无 EOF 语义，轮询 try_wait + 超时即可保证在有界时间内返回。
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp_dir = std::env::temp_dir().join(format!(
        "rw_tool_{}_{}_{}",
        std::process::id(),
        now_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建临时输出目录失败：{e}"))?;
    let out_path = tmp_dir.join("stdout.log");
    let err_path = tmp_dir.join("stderr.log");
    let out_file = fs::File::create(&out_path).map_err(|e| format!("创建 stdout 临时文件失败：{e}"))?;
    let err_file = fs::File::create(&err_path).map_err(|e| format!("创建 stderr 临时文件失败：{e}"))?;

    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let spawn = cmd.spawn();
    drop(cmd);
    let read_and_cleanup = || -> (String, String) {
        let so = fs::read(&out_path).map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
        let se = fs::read(&err_path).map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();
        let _ = fs::remove_dir_all(&tmp_dir);
        (so, se)
    };
    let mut child = match spawn {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(format!("无法启动 {}：{e}", exe.display()));
        }
    };
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir_all(&tmp_dir);
                return Err(format!("等待进程失败：{e}"));
            }
        }
    }
    if timed_out {
        let _ = read_and_cleanup();
        return Err(format!(
            "执行 {} 超时（{} 秒）",
            exe.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
            timeout.as_secs()
        ));
    }
    let (stdout, stderr) = read_and_cleanup();
    Ok(ToolOutput {
        code: child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1),
        stdout,
        stderr,
    })
}

fn combine_output(o: &ToolOutput) -> String {
    let mut parts: Vec<String> = Vec::new();
    let so = o.stdout.trim();
    let se = o.stderr.trim();
    if !so.is_empty() {
        parts.push(so.to_string());
    }
    if !se.is_empty() {
        parts.push(se.to_string());
    }
    parts.join("\n")
}

fn first_line(text: &str) -> Option<String> {
    text.lines().map(|l| l.trim()).find(|l| !l.is_empty()).map(|l| l.to_string())
}

fn last_non_empty_line(text: &str) -> String {
    text.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).last().unwrap_or("").to_string()
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}…")
    }
}

fn root_str(state: &AppState) -> String {
    state.root.to_string_lossy().replace('\\', "/")
}

fn config_str(state: &AppState) -> String {
    state.config_path.to_string_lossy().replace('\\', "/")
}

pub fn agent_start_args(root: &str, config: &str) -> Vec<String> {
    vec!["start".into(), "--root".into(), root.into(), "--config".into(), config.into()]
}

pub fn agent_stop_args(root: &str, config: &str) -> Vec<String> {
    vec!["stop".into(), "--root".into(), root.into(), "--config".into(), config.into()]
}

pub fn notify_test_args(config: &str, root: &str, channel: &str, send: bool) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--config".into(),
        config.into(),
        "--root".into(),
        root.into(),
        "notify".into(),
        "test".into(),
        "--channel".into(),
        channel.into(),
    ];
    if send {
        args.push("--send".into());
    }
    args
}

pub fn autostart_args(mode: Option<bool>, command: Option<&str>) -> Vec<String> {
    autostart_args_with_watchdog(mode, command, None)
}

/// `autostart_args` 解耦版：`--enable` 且 `watchdog_command` 非空时附加 `--watchdog-command`；
/// `--disable` / `--status` 一律不带。
pub fn autostart_args_with_watchdog(
    mode: Option<bool>,
    command: Option<&str>,
    watchdog_command: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["autostart".into()];
    match mode {
        Some(true) => {
            args.push("--enable".into());
            if let Some(cmd) = command {
                if !cmd.trim().is_empty() {
                    args.push("--command".into());
                    args.push(cmd.to_string());
                }
            }
            if let Some(wd) = watchdog_command {
                if !wd.trim().is_empty() {
                    args.push("--watchdog-command".into());
                    args.push(wd.to_string());
                }
            }
        }
        Some(false) => args.push("--disable".into()),
        None => args.push("--status".into()),
    }
    args.push("--json".into());
    args
}

/// 自启/看门狗拉起监控用的命令行：
/// `"<tool_dir>\rw-agent-cli.exe" start --if-desired --root "<root>" --config "<config_path>"`。
/// `--if-desired` 保证用户手动停止监控（desired=false）后看门狗不会把它拉起来。
pub fn build_autostart_command(tool_dir: &Path, root: &Path, config: &Path) -> String {
    let exe = tool_dir.join("rw-agent-cli.exe");
    format!(
        "\"{}\" start --if-desired --root \"{}\" --config \"{}\"",
        exe.to_string_lossy().replace('/', "\\"),
        root.to_string_lossy().replace('/', "\\"),
        config.to_string_lossy().replace('/', "\\")
    )
}

/// Run 开机自启用的托盘界面命令行：`"<tool_dir>\rw-app.exe" --tray --root "<root>"`。
/// `rw-app` 只解析 `--root`（不解析 `--config`，`config_path` 固定为 `<root>/config.yaml`），
/// 因此只传 `--tray` 与 `--root`，不写无效 `--config`。
pub fn build_tray_autostart_command(tool_dir: &Path, root: &Path, _config: &Path) -> String {
    let exe = tool_dir.join("rw-app.exe");
    format!(
        "\"{}\" --tray --root \"{}\"",
        exe.to_string_lossy().replace('/', "\\"),
        root.to_string_lossy().replace('/', "\\")
    )
}

#[derive(Debug, Clone, Serialize)]
pub struct ControlResult {
    pub ok: bool,
    pub message: String,
    pub output: String,
    pub error: Option<String>,
}

impl ControlResult {
    fn err(message: String, error: Option<String>) -> Self {
        Self { ok: false, message, output: String::new(), error }
    }
}

pub fn start_monitor_impl(state: &AppState) -> ControlResult {
    let Some(exe) = resolve_tool(state, "rw-agent-cli.exe") else {
        let msg = "未找到 rw-agent-cli.exe（应与 rw-app 位于同一目录）".to_string();
        return ControlResult::err(msg.clone(), Some(msg));
    };
    let args = agent_start_args(&root_str(state), &config_str(state));
    match run_tool(&exe, &args, Duration::from_secs(15)) {
        Ok(o) => {
            let ok = o.code == 0;
            let output = combine_output(&o);
            let message = if ok {
                first_line(&o.stdout).unwrap_or_else(|| "已请求启动监控".into())
            } else {
                first_line(&o.stderr)
                    .or_else(|| first_line(&o.stdout))
                    .unwrap_or_else(|| format!("启动失败（exit={}）", o.code))
            };
            ControlResult { ok, message, output, error: if ok { None } else { Some(format!("exit={}", o.code)) } }
        }
        Err(e) => ControlResult::err("启动监控失败".into(), Some(e)),
    }
}

/// `rw-agent-cli start --if-desired --root ... --config ...`（尊重用户手动停止时的 `desired=false`）。
pub fn agent_start_if_desired_args(root: &str, config: &str) -> Vec<String> {
    vec![
        "start".into(),
        "--if-desired".into(),
        "--root".into(),
        root.into(),
        "--config".into(),
        config.into(),
    ]
}

/// UI 启动时按 `desired` 幂等确保监控在跑：不强行拉起用户手动停掉的监控。
pub fn start_monitor_if_desired_impl(state: &AppState) -> ControlResult {
    let Some(exe) = resolve_tool(state, "rw-agent-cli.exe") else {
        let msg = "未找到 rw-agent-cli.exe（应与 rw-app 位于同一目录）".to_string();
        return ControlResult::err(msg.clone(), Some(msg));
    };
    let args = agent_start_if_desired_args(&root_str(state), &config_str(state));
    match run_tool(&exe, &args, Duration::from_secs(15)) {
        Ok(o) => {
            let ok = o.code == 0;
            let output = combine_output(&o);
            let message = if ok {
                first_line(&o.stdout).unwrap_or_else(|| "已按 desired 检查并请求启动监控".into())
            } else {
                first_line(&o.stderr)
                    .or_else(|| first_line(&o.stdout))
                    .unwrap_or_else(|| format!("启动失败（exit={}）", o.code))
            };
            ControlResult { ok, message, output, error: if ok { None } else { Some(format!("exit={}", o.code)) } }
        }
        Err(e) => ControlResult::err("启动监控失败".into(), Some(e)),
    }
}

pub fn stop_monitor_impl(state: &AppState) -> ControlResult {
    let Some(exe) = resolve_tool(state, "rw-agent-cli.exe") else {
        let msg = "未找到 rw-agent-cli.exe（应与 rw-app 位于同一目录）".to_string();
        return ControlResult::err(msg.clone(), Some(msg));
    };
    let args = agent_stop_args(&root_str(state), &config_str(state));
    match run_tool(&exe, &args, Duration::from_secs(25)) {
        Ok(o) => {
            let ok = o.code == 0;
            let output = combine_output(&o);
            let message = if ok {
                first_line(&o.stdout).unwrap_or_else(|| "已请求停止监控".into())
            } else {
                first_line(&o.stderr)
                    .or_else(|| first_line(&o.stdout))
                    .unwrap_or_else(|| format!("停止失败（exit={}）", o.code))
            };
            ControlResult { ok, message, output, error: if ok { None } else { Some(format!("exit={}", o.code)) } }
        }
        Err(e) => ControlResult::err("停止监控失败".into(), Some(e)),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NotifyTestResult {
    pub ok: bool,
    pub channel: String,
    pub sent: bool,
    pub output: String,
    pub error: Option<String>,
}

fn redact_notify_tool_output(o: &ToolOutput, cfg: Option<&AppConfig>) -> ToolOutput {
    let clean = |text: &str| match cfg {
        Some(c) => rw_core::redact::redact_text(text, c),
        None => rw_core::redact::redact_text_urls(text),
    };
    ToolOutput { code: o.code, stdout: clean(&o.stdout), stderr: clean(&o.stderr) }
}

pub fn test_notify_impl(state: &AppState, channel: &str, send: bool) -> NotifyTestResult {
    let channel = if channel.trim().is_empty() { "wecom_bot".to_string() } else { channel.trim().to_ascii_lowercase() };
    if !matches!(channel.as_str(), "wecom_bot" | "webhook" | "wxpusher" | "serverchan") {
        return NotifyTestResult {
            ok: false,
            channel,
            sent: false,
            output: String::new(),
            error: Some("不支持的推送渠道（可用：wecom_bot / webhook / wxpusher / serverchan；none/log 仅打印日志不真实发送，故拒绝测试）".into()),
        };
    }
    let Some(exe) = resolve_tool(state, "rw-core-cli.exe") else {
        return NotifyTestResult {
            ok: false,
            channel,
            sent: send,
            output: String::new(),
            error: Some("未找到 rw-core-cli.exe（应与 rw-app 位于同一目录）".into()),
        };
    };
    let args = notify_test_args(&config_str(state), &root_str(state), &channel, send);
    let cfg = load_config_with_root(&state.config_path, Some(&state.root)).ok();
    match run_tool(&exe, &args, Duration::from_secs(20)) {
        Ok(o) => {
            let ok = o.code == 0;
            let clean = redact_notify_tool_output(&o, cfg.as_ref());
            let output = combine_output(&clean);
            let error = if ok {
                None
            } else {
                Some(
                    first_line(&clean.stderr)
                        .or_else(|| first_line(&clean.stdout))
                        .unwrap_or_else(|| format!("exit={}", o.code)),
                )
            };
            NotifyTestResult { ok, channel, sent: send, output, error }
        }
        Err(e) => {
            let safe_err = match cfg.as_ref() {
                Some(c) => rw_core::redact::redact_text(&e, c),
                None => rw_core::redact::redact_text_urls(&e),
            };
            NotifyTestResult { ok: false, channel, sent: send, output: String::new(), error: Some(safe_err) }
        },
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AutostartResult {
    pub ok: bool,
    pub enabled: bool,
    pub key: Option<String>,
    pub value_name: Option<String>,
    pub command: Option<String>,
    pub message: String,
    pub error: Option<String>,
    // F7-B1/B2 看门狗计划任务字段（rw-aux-cli 透传）
    pub watchdog_enabled: Option<bool>,
    pub watchdog_task: Option<String>,
    pub watchdog_error: Option<String>,
}

pub fn parse_autostart_json(text: &str) -> Result<AutostartResult, String> {
    let v: serde_json::Value = serde_json::from_str(text.trim()).map_err(|e| format!("开机自启输出无法解析：{e}"))?;
    if !v.is_object() {
        return Err("开机自启输出不是 JSON 对象".into());
    }
    let raw_ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
    let action = v.get("action").and_then(|x| x.as_str()).unwrap_or("");
    let enabled = v
        .get("enabled")
        .and_then(|x| x.as_bool())
        .unwrap_or(action == "enable");
    let watchdog_enabled = v.get("watchdog_enabled").and_then(|x| x.as_bool());
    let watchdog_error = v
        .get("watchdog_error")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let backend_err = v
        .get("error")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let backend_msg = v
        .get("message")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // enable 时看门狗未装上属于部分失败（Run 已开但看门狗未生效），如实反映 enabled 与 ok。
    let wd_failed = watchdog_error.is_some() || (action == "enable" && watchdog_enabled == Some(false));
    let ok = raw_ok && !wd_failed;
    let message = if ok {
        if action == "enable" {
            "开机自启已开启".to_string()
        } else if action == "disable" {
            "开机自启已关闭".to_string()
        } else if enabled {
            "开机自启已开启".to_string()
        } else {
            "开机自启未开启".to_string()
        }
    } else if action == "enable" && wd_failed {
        if enabled {
            "启动项已开启，但看门狗未生效".to_string()
        } else {
            "开机自启未完成全部设置".to_string()
        }
    } else if action == "disable" && wd_failed {
        if enabled {
            "启动项状态异常，且看门狗移除失败".to_string()
        } else {
            "启动项已关闭，但看门狗移除失败".to_string()
        }
    } else if let Some(m) = backend_msg {
        m
    } else if let Some(e) = watchdog_error.clone().or_else(|| backend_err.clone()) {
        e
    } else {
        "开机自启操作失败".to_string()
    };
    Ok(AutostartResult {
        ok,
        enabled,
        key: v.get("key").and_then(|x| x.as_str()).map(|s| s.to_string()),
        value_name: v
            .get("value_name")
            .or_else(|| v.get("value"))
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()),
        command: v.get("command").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string()),
        message,
        error: if ok { None } else { watchdog_error.clone().or(backend_err) },
        watchdog_enabled,
        watchdog_task: v.get("watchdog_task").and_then(|x| x.as_str()).map(|s| s.to_string()),
        watchdog_error,
    })
}

/// 自检模式下状态查询附加 `--registry-only`，避免隔离自检触发 schtasks 查询。
pub fn autostart_status_extra_args(selftest: bool) -> Vec<String> {
    if selftest {
        vec!["--registry-only".to_string()]
    } else {
        Vec::new()
    }
}

/// 外部 `rw-aux-cli` 输出 → `AutostartResult`：只要 stdout 是合法 JSON 就优先解析（非 0 退出码也保留部分失败细节）。
pub fn autostart_output_to_result(exit_ok: bool, code: i32, stdout: &str, stderr: &str) -> AutostartResult {
    if let Ok(r) = parse_autostart_json(stdout) {
        return r;
    }
    let _ = exit_ok;
    let err = first_line(stderr).or_else(|| first_line(stdout)).unwrap_or_else(|| format!("exit={code}"));
    AutostartResult {
        ok: false,
        message: format!("开机自启操作失败：{err}"),
        error: Some(err),
        ..Default::default()
    }
}

/// 自启是否完整成功（Run + 看门狗全部生效且无错误字段）。
pub fn autostart_fully_ok(r: &AutostartResult) -> bool {
    r.ok
        && r.error.is_none()
        && r.watchdog_error.as_deref().map(str::trim).unwrap_or("").is_empty()
        && r.watchdog_enabled != Some(false)
}

/// 自启标记写入计划纯函数（由 `set_autostart_impl` 实际调用）：
/// - enable 完整成功 → initialized=true + tray_v=1；
/// - enable 部分失败且 Run 已开（r.enabled=true）→ 写 initialized=true + tray_v=0（覆盖旧 tray_v=1，下次走迁移分支补装狗）；
/// - enable 但 Run 也未开 → 不写新标记；
/// - disable 且 Run 实际已关闭（无论狗删除成败）→ initialized=true + tray_v=1（尊重用户关闭选择，重启不强开）；
/// - disable 但 Run 仍开启 → 不写新标记（保留原配置标记）。
pub(crate) fn autostart_marker_updates(enable: bool, r: &AutostartResult) -> Vec<(&'static str, Value)> {
    if enable {
        if autostart_fully_ok(r) {
            vec![("autostart_initialized", Value::Bool(true)), ("autostart_tray_v", Value::from(1))]
        } else if r.enabled {
            // tray_v 写整数 0（needs_tray_autostart_migration 用 as_i64 判断 != Some(1)），覆盖旧 tray_v=1 保证重启补装狗
            vec![("autostart_initialized", Value::Bool(true)), ("autostart_tray_v", Value::from(0))]
        } else {
            Vec::new()
        }
    } else if !r.enabled {
        vec![("autostart_initialized", Value::Bool(true)), ("autostart_tray_v", Value::from(1))]
    } else {
        Vec::new()
    }
}

/// 启动时是否需要执行自启写入（首次默认开启 `!initialized` 或迁移/部分失败补装 `needs_migration`）。
/// `ensure_default_autostart_inner` 实际调用本函数决定是否进入 `set_autostart_impl(true)` 分支。
pub(crate) fn should_auto_enable_on_startup(initialized: bool, needs_migration: bool) -> bool {
    !initialized || needs_migration
}

fn autostart_call(
    state: &AppState,
    mode: Option<bool>,
    command: Option<&str>,
    watchdog_command: Option<&str>,
) -> AutostartResult {
    let Some(exe) = resolve_tool(state, "rw-aux-cli.exe") else {
        return AutostartResult {
            ok: false,
            message: "未找到 rw-aux-cli.exe（应与 rw-app 位于同一目录）".into(),
            error: Some("未找到 rw-aux-cli.exe".into()),
            ..Default::default()
        };
    };
    let mut args = autostart_args_with_watchdog(mode, command, watchdog_command);
    if mode.is_none() {
        args.extend(autostart_status_extra_args(selftest_active()));
    }
    match run_tool(&exe, &args, Duration::from_secs(10)) {
        Ok(o) => autostart_output_to_result(o.code == 0, o.code, &o.stdout, &o.stderr),
        Err(e) => AutostartResult { ok: false, message: "开机自启操作失败".into(), error: Some(e), ..Default::default() },
    }
}

pub fn autostart_status_impl(state: &AppState) -> AutostartResult {
    autostart_call(state, None, None, None)
}

/// 用户显式开关自启：enable 时 Run 用托盘命令 `rw-app.exe --tray --root ...`，
/// 看门狗计划任务用 `rw-agent-cli.exe start --if-desired ...`；
/// 生产与测试共用的标记计划应用入口（实际写 local YAML）。
pub(crate) fn apply_autostart_marker_plan(state: &AppState, enable: bool, r: &AutostartResult) {
    for (key, val) in autostart_marker_updates(enable, r) {
        if let Err(e) = write_local_yaml_leaf(state, &["ui", key], val) {
            eprintln!("room-watch: 记录 ui.{key} 失败：{e}");
        }
    }
}

/// 按 `autostart_marker_updates` 决策计划写入 `ui.autostart_initialized` / `ui.autostart_tray_v`。
pub fn set_autostart_impl(state: &AppState, enable: bool) -> AutostartResult {
    let run_cmd = if enable {
        Some(build_tray_autostart_command(&state.tool_dir, &state.root, &state.config_path))
    } else {
        None
    };
    let wd_cmd = if enable {
        Some(build_autostart_command(&state.tool_dir, &state.root, &state.config_path))
    } else {
        None
    };
    let r = autostart_call(state, Some(enable), run_cmd.as_deref(), wd_cmd.as_deref());
    apply_autostart_marker_plan(state, enable, &r);
    r
}

fn selftest_active() -> bool {
    std::env::var_os("RW_UI_SELFTEST").is_some() || std::env::args().any(|a| a == "--selftest")
}

/// 是否需要从旧的「Run 直接拉 agent」迁移到「Run 拉托盘 + 看门狗拉 agent」。
/// 仅当 `ui.autostart_initialized == true` 且整数 `ui.autostart_tray_v != 1` 时为 true。
pub fn needs_tray_autostart_migration(doc: &Value) -> bool {
    let ui = doc.get("ui");
    let initialized = ui
        .and_then(|u| u.get("autostart_initialized"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let tray_v = ui.and_then(|u| u.get("autostart_tray_v")).and_then(|v| v.as_i64());
    initialized && tray_v != Some(1)
}

/// 是否含 `--tray`（开机自启驻留托盘模式，不弹主窗口）。
pub fn tray_autostart_mode(args: &[String]) -> bool {
    args.iter().any(|a| a == "--tray")
}

fn read_local_yaml_doc(state: &AppState) -> Value {
    let p = local_config_path(state);
    fs::read_to_string(p)
        .ok()
        .and_then(|t| serde_yaml::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null)
}

/// 首次运行默认开启自启 + 看门狗任务（main.rs setup 调用；selftest 跳过）。
pub fn ensure_default_autostart(state: &AppState) {
    ensure_default_autostart_inner(state, selftest_active());
}

/// 与 [`ensure_default_autostart`] 同逻辑，`skip=true` 时直接返回（便于单测）。
/// 分支条件统一由 `should_auto_enable_on_startup(initialized, needs_migration)` 决定；
/// 标记写入统一由 `set_autostart_impl` 内的 `autostart_marker_updates` 决定：
/// - 手动关闭（Run 已关）后 initialized=true 且 tray_v=1 → `should_auto_enable_on_startup` 为 false，绝不强开；
/// - enable 部分失败（initialized=true、tray_v≠1）→ 走迁移分支调 `set_autostart_impl(true)` 幂等重试补装狗。
pub fn ensure_default_autostart_inner(state: &AppState, skip: bool) {
    if skip {
        return;
    }
    let initialized = read_ui_autostart_initialized(state);
    let needs_migration = needs_tray_autostart_migration(&read_local_yaml_doc(state));
    if !should_auto_enable_on_startup(initialized, needs_migration) {
        return;
    }
    let r = set_autostart_impl(state, true);
    if !autostart_fully_ok(&r) {
        let msg = r.error.clone().unwrap_or_else(|| r.message.clone());
        let stage = if initialized { "自启迁移/补装" } else { "默认开启开机自启" };
        eprintln!("room-watch: {stage}未完整成功（忽略，下次启动按标记规则处理）：{msg}");
    }
}

fn root_instance_hash(root: &Path) -> String {
    let norm = normalize_lexical(root).unwrap_or_else(|| root.to_path_buf());
    let key = path_key(&norm);
    let key = key.trim_end_matches('/');
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// 单实例互斥体名：`Local\room-watch-app-<root 路径 FNV-1a 64 位哈希>`。
pub fn single_instance_mutex_name(root: &Path) -> String {
    format!("Local\\room-watch-app-{}", root_instance_hash(root))
}

/// 单实例唤出事件名（自动复位）：`Local\room-watch-show-<同一 root 哈希>`。
pub fn single_instance_event_name(root: &Path) -> String {
    format!("Local\\room-watch-show-{}", root_instance_hash(root))
}

// ---------------------------------------------------------------- onboarding (F2a)

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CameraListResult {
    pub ok: bool,
    pub videos: Vec<String>,
    pub audios: Vec<String>,
    pub error: Option<String>,
}

pub fn media_list_args() -> Vec<String> {
    vec!["probe".into(), "--list".into(), "--json".into()]
}

/// 解析 `rw-media-cli probe --list --json` 的输出：取最后一个可解析且含 `ok` 的 JSON 行
/// （容忍 stdout 混入其它日志行）。
pub fn parse_camera_list_output(stdout: &str) -> Result<CameraListResult, String> {
    let mut last_err = "rw-media-cli 没有输出设备列表".to_string();
    for line in stdout.lines().rev() {
        let t = line.trim();
        if t.is_empty() || !t.starts_with('{') {
            continue;
        }
        let v: serde_json::Value = match serde_json::from_str(t) {
            Ok(v) => v,
            Err(e) => {
                if last_err.starts_with("rw-media-cli") {
                    last_err = format!("设备列表输出无法解析：{e}");
                }
                continue;
            }
        };
        let Some(ok) = v.get("ok").and_then(|x| x.as_bool()) else {
            continue;
        };
        let names = |key: &str| -> Vec<String> {
            v.get(key)
                .and_then(|x| x.as_array())
                .map(|a| a.iter().filter_map(|n| n.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default()
        };
        let error = v.get("error").and_then(|x| x.as_str()).map(|s| s.to_string());
        return Ok(CameraListResult {
            ok,
            videos: if ok { names("videos") } else { Vec::new() },
            audios: if ok { names("audios") } else { Vec::new() },
            error: if ok { error } else { Some(error.unwrap_or_else(|| "设备枚举失败".into())) },
        });
    }
    Err(last_err)
}

pub fn list_cameras_impl(state: &AppState) -> CameraListResult {
    let Some(exe) = resolve_tool(state, "rw-media-cli.exe") else {
        return CameraListResult {
            ok: false,
            videos: Vec::new(),
            audios: Vec::new(),
            error: Some("未找到 rw-media-cli.exe（应与 rw-app 位于同一目录）".into()),
        };
    };
    match run_tool(&exe, &media_list_args(), Duration::from_secs(10)) {
        Ok(o) => match parse_camera_list_output(&o.stdout) {
            Ok(r) => r,
            Err(e) => {
                let detail = last_non_empty_line(&o.stderr);
                let error = if detail.is_empty() {
                    format!("{e}（exit={}）", o.code)
                } else {
                    format!("{e}：{}", truncate_chars(&detail, 300))
                };
                CameraListResult { ok: false, videos: Vec::new(), audios: Vec::new(), error: Some(error) }
            }
        },
        Err(e) => CameraListResult { ok: false, videos: Vec::new(), audios: Vec::new(), error: Some(e) },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeCameraResult {
    pub ok: bool,
    pub image_path: Option<String>,
    pub message: String,
    pub error: Option<String>,
}

pub fn probe_camera_out_path(root: &Path) -> PathBuf {
    root.join("var").join("state").join("probe_camera.jpg")
}

pub fn enroll_shot_out_path(root: &Path) -> PathBuf {
    root.join("var").join("state").join("enroll_shot.jpg")
}

pub fn probe_camera_args(device: u32, out: &str, config: Option<&str>) -> Vec<String> {
    probe_camera_selection_args(Some(device), None, out, config).unwrap_or_default()
}

/// 构造 probe 参数：显式 device 优先且不带 --source；source 草稿非空带 --source 且绝不带 --device；
/// 两者都空则不传 --device/--source，让 CLI 按合并配置 camera.source/camera.index 自选。
pub fn probe_camera_selection_args(
    device: Option<u32>,
    source: Option<&str>,
    out: &str,
    config: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut args: Vec<String> = vec!["probe".into()];
    if let Some(d) = device {
        if d > 64 {
            return Err("摄像头编号需在 0–64 之间".into());
        }
        args.push("--device".into());
        args.push(d.to_string());
    } else if let Some(raw) = source {
        let s = raw.trim();
        if !s.is_empty() {
            if s.chars().count() > 2048 || s.chars().any(|c| c.is_control() || c == '\0') {
                return Err("摄像头来源不合法（长度需 ≤2048 且不含控制字符）".into());
            }
            args.push("--source".into());
            args.push(s.to_string());
        }
    }
    args.push("--out".into());
    args.push(out.to_string());
    if let Some(cfg) = config.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        args.push("--config".into());
        args.push(cfg.to_string());
    }
    Ok(args)
}

/// 文本脱敏：先掩码任意 URL userinfo 密码，再用 AppConfig 凭据替换。
fn redact_probe_message(text: &str, app: Option<&AppConfig>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(p) = rest.find("://") {
        out.push_str(&rest[..p + 3]);
        let after = &rest[p + 3..];
        let end = after.find(|c: char| c == '/' || c.is_whitespace() || c.is_control()).unwrap_or(after.len());
        let auth = &after[..end];
        if let Some(at) = auth.rfind('@') {
            let ui = &auth[..at];
            if let Some(colon) = ui.find(':') {
                out.push_str(&ui[..colon]);
                out.push_str(":***@");
            } else {
                out.push_str(ui);
                out.push('@');
            }
            out.push_str(&after[at + 1..end]);
        } else {
            out.push_str(&after[..end]);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    match app {
        Some(a) => rw_core::redact::redact_text(&out, a),
        None => out,
    }
}

fn capture_selection_frame_to(
    state: &AppState,
    device: Option<u32>,
    source: Option<&str>,
    out: &Path,
) -> Result<String, String> {
    // 前置参数校验（device=65 等须先于工具查找报错，与原 capture_frame_to 顺序一致）
    probe_camera_selection_args(device, source, "", None)?;
    let Some(exe) = resolve_tool(state, "rw-media-cli.exe") else {
        return Err("未找到 rw-media-cli.exe（应与 rw-app 位于同一目录）".into());
    };
    let app_cfg = load_config_with_root(&state.config_path, Some(&state.root)).ok();
    let mut budget_ms = 5000u64.saturating_add(5000u64);
    if let Some(cam) = app_cfg.as_ref().and_then(|a| a.camera.as_ref()) {
        let o = cam.get("open_timeout_ms").and_then(|v| v.as_u64()).unwrap_or(5000);
        let r = cam.get("read_timeout_ms").and_then(|v| v.as_u64()).unwrap_or(5000);
        budget_ms = o.saturating_add(r);
    }
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建预览目录失败：{e}"))?;
    }
    let _ = fs::remove_file(out);
    let out_str = out.to_string_lossy().replace('\\', "/");
    let cfg = if state.config_path.is_file() { Some(config_str(state)) } else { None };
    let args = probe_camera_selection_args(device, source, &out_str, cfg.as_deref())?;
    let timeout = Duration::from_secs(25).max(Duration::from_millis(budget_ms) + Duration::from_secs(15));
    match run_tool(&exe, &args, timeout) {
        Ok(o) => {
            if o.code == 0 && out.is_file() {
                let abs = fs::canonicalize(out).unwrap_or_else(|_| out.to_path_buf());
                Ok(abs.to_string_lossy().replace('\\', "/"))
            } else if o.code == 0 {
                Err("rw-media-cli 未写出预览图".into())
            } else {
                let mut detail = last_non_empty_line(&o.stderr);
                if detail.is_empty() {
                    detail = last_non_empty_line(&o.stdout);
                }
                let detail = redact_probe_message(&detail, app_cfg.as_ref());
                Err(if detail.is_empty() {
                    format!("抓拍失败（exit={}）", o.code)
                } else {
                    truncate_chars(&detail, 300)
                })
            }
        }
        Err(e) => Err(e),
    }
}

/// 用 rw-media-cli 抓一帧到 `out`，成功返回绝对路径（正斜杠）。
fn capture_frame_to(state: &AppState, device: u32, out: &Path) -> Result<String, String> {
    if device > 64 {
        return Err("摄像头编号需在 0–64 之间".into());
    }
    let Some(exe) = resolve_tool(state, "rw-media-cli.exe") else {
        return Err("未找到 rw-media-cli.exe（应与 rw-app 位于同一目录）".into());
    };
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建预览目录失败：{e}"))?;
    }
    let _ = fs::remove_file(out);
    let out_str = out.to_string_lossy().replace('\\', "/");
    let cfg = if state.config_path.is_file() { Some(config_str(state)) } else { None };
    let args = probe_camera_args(device, &out_str, cfg.as_deref());
    match run_tool(&exe, &args, Duration::from_secs(25)) {
        Ok(o) => {
            if o.code == 0 && out.is_file() {
                let abs = fs::canonicalize(out).unwrap_or_else(|_| out.to_path_buf());
                Ok(abs.to_string_lossy().replace('\\', "/"))
            } else if o.code == 0 {
                Err("rw-media-cli 未写出预览图".into())
            } else {
                let mut detail = last_non_empty_line(&o.stderr);
                if detail.is_empty() {
                    detail = last_non_empty_line(&o.stdout);
                }
                Err(if detail.is_empty() {
                    format!("抓拍失败（exit={}）", o.code)
                } else {
                    truncate_chars(&detail, 300)
                })
            }
        }
        Err(e) => Err(e),
    }
}

pub fn probe_camera_impl(state: &AppState, device: u32) -> ProbeCameraResult {
    probe_camera_selection_impl(state, Some(device), None)
}

pub fn probe_camera_selection_impl(state: &AppState, device: Option<u32>, source: Option<&str>) -> ProbeCameraResult {
    let out = probe_camera_out_path(&state.root);
    match capture_selection_frame_to(state, device, source, &out) {
        Ok(path) => ProbeCameraResult { ok: true, image_path: Some(path), message: "画面正常".into(), error: None },
        Err(e) => ProbeCameraResult { ok: false, image_path: None, message: "抓拍失败".into(), error: Some(e) },
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct EnrollOwnerResult {
    pub ok: bool,
    pub message: String,
    pub templates_added: u32,
    pub error: Option<String>,
}

pub fn enroll_owner_args(
    name: &str,
    img: &str,
    store: &str,
    config: &str,
    models_dir: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "enroll".into(),
        "--name".into(),
        name.into(),
        "--img".into(),
        img.into(),
        "--kind".into(),
        "owner".into(),
        "--store".into(),
        store.into(),
        "--config".into(),
        config.into(),
    ];
    if let Some(md) = models_dir.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        args.push("--models-dir".into());
        args.push(md.to_string());
    }
    args
}

/// 从 `rw-vision-cli enroll` 的标准输出里解析 `templates=N`（需同一行含 `status=ok`）。
pub fn parse_enroll_templates(stdout: &str) -> Option<u32> {
    for line in stdout.lines() {
        if !line.contains("status=ok") || !line.contains("enroll") {
            continue;
        }
        for tok in line.split_whitespace() {
            if let Some(v) = tok.strip_prefix("templates=") {
                if let Ok(n) = v.parse::<u32>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

pub fn validate_enroll_image_path(state: &AppState, raw: &str) -> Result<PathBuf, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err("请先指定照片文件（或先用摄像头拍一张）".into());
    }
    let p = Path::new(t);
    let joined = if p.is_absolute() { p.to_path_buf() } else { state.root.join(p) };
    if !joined.is_file() {
        return Err(format!("照片文件不存在：{}", joined.display()));
    }
    let ext = joined
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "png") {
        return Err("照片格式只支持 jpg / jpeg / png".into());
    }
    Ok(joined)
}

pub fn enroll_owner_impl(
    state: &AppState,
    name: &str,
    image_path: Option<&str>,
    use_camera: bool,
    device: Option<u32>,
) -> EnrollOwnerResult {
    let fail = |message: &str, err: String| EnrollOwnerResult {
        ok: false,
        message: message.to_string(),
        templates_added: 0,
        error: Some(err),
    };
    let name = match validate_person_name(name) {
        Ok(n) => n,
        Err(e) => return fail("称呼不合法", e),
    };
    let img_path: PathBuf = if use_camera {
        let out = enroll_shot_out_path(&state.root);
        match capture_frame_to(state, device.unwrap_or(0), &out) {
            Ok(p) => PathBuf::from(p),
            Err(e) => return fail("抓拍失败", e),
        }
    } else {
        match validate_enroll_image_path(state, image_path.unwrap_or("")) {
            Ok(p) => p,
            Err(e) => return fail("照片不可用", e),
        }
    };
    let Some(exe) = resolve_tool(state, "rw-vision-cli.exe") else {
        return fail("注册失败", "未找到 rw-vision-cli.exe（应与 rw-app 位于同一目录）".into());
    };
    let img_str = img_path.to_string_lossy().replace('\\', "/");
    let store = state
        .paths
        .identity_dir()
        .join("templates.json")
        .to_string_lossy()
        .replace('\\', "/");
    let cfg = config_str(state);
    let models_dir = {
        let d = state.tool_dir.join("models");
        if d.is_dir() {
            Some(d.to_string_lossy().replace('\\', "/"))
        } else {
            None
        }
    };
    let args = enroll_owner_args(&name, &img_str, &store, &cfg, models_dir.as_deref());
    match run_tool(&exe, &args, Duration::from_secs(120)) {
        Ok(o) => {
            if o.code == 0 {
                if let Some(n) = parse_enroll_templates(&o.stdout) {
                    return EnrollOwnerResult {
                        ok: true,
                        message: format!("已注册（模板数 {n}）"),
                        templates_added: n,
                        error: None,
                    };
                }
                return fail(
                    "注册失败",
                    format!(
                        "rw-vision-cli 输出无法解析：{}",
                        truncate_chars(&last_non_empty_line(&o.stdout), 200)
                    ),
                );
            }
            let mut detail = last_non_empty_line(&o.stderr);
            if detail.is_empty() {
                detail = last_non_empty_line(&o.stdout);
            }
            fail(
                "注册失败",
                if detail.is_empty() { format!("exit={}", o.code) } else { truncate_chars(&detail, 400) },
            )
        }
        Err(e) => fail("注册失败", e),
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rw-app-lib-{tag}-{}-{}", std::process::id(), now_ms()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const BASE_CONFIG: &str = "camera:\n  index: 1\n  source: 'rtsp://user:pass@192.168.1.64:554/Streaming/Channels/101'\nvision:\n  thresholds:\n    cluster: 0.5\nnotify:\n  channel: wecom_bot\n  wecom_bot:\n    webhook: 'https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=SECRETKEY123'\n    send_video: true\n    events: true\nmonitor:\n  heartbeat_url: 'https://hc-ping.com/uuid-token-xyz'\nsnapshot:\n  keep_days: 14\nrecord:\n  pre_roll_seconds: 5\n  max_seconds: 240\nvoice:\n  enabled: false\n  text: '测试播报'\n  cooldown_seconds: 30\n  volume_mode: session\nheartbeat:\n  interval_minutes: 15\n";

    fn emb_blob(seed: usize) -> Vec<u8> {
        let mut v = [0f32; EMBED_DIM];
        v[seed % EMBED_DIM] = 1.0;
        let mut b = Vec::with_capacity(EMBED_DIM * 4);
        for x in v.iter() {
            b.extend_from_slice(&x.to_le_bytes());
        }
        b
    }

    fn fixture(tag: &str) -> PathBuf {
        let root = temp_root(tag);
        fs::write(root.join("config.yaml"), BASE_CONFIG).unwrap();
        fs::create_dir_all(root.join("var/db")).unwrap();
        fs::create_dir_all(root.join("data/identity/faces")).unwrap();
        let face = root.join("data/identity/faces/s1.jpg");
        fs::write(&face, b"jpg").unwrap();
        let face_str = face.to_string_lossy().replace('\\', "/");
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE persons(id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, name TEXT, created_at INTEGER NOT NULL);
             CREATE TABLE clusters(id INTEGER PRIMARY KEY AUTOINCREMENT, person_id INTEGER NOT NULL, centroid BLOB NOT NULL,
               best_face_path TEXT, best_quality REAL NOT NULL DEFAULT 0, first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL,
               hits INTEGER NOT NULL DEFAULT 0, last_hit_at INTEGER, prompted_at INTEGER);
             CREATE TABLE cluster_reps(cluster_id INTEGER NOT NULL, idx INTEGER NOT NULL, vec BLOB NOT NULL, quality REAL NOT NULL, PRIMARY KEY(cluster_id, idx));
             CREATE TABLE embeddings(id INTEGER PRIMARY KEY AUTOINCREMENT, person_id INTEGER NOT NULL, cluster_id INTEGER, vec BLOB NOT NULL,
               source TEXT, quality REAL NOT NULL DEFAULT 0, face_path TEXT, created_at INTEGER NOT NULL);",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO persons(id,kind,name,created_at) VALUES(1,'stranger',NULL,1000),(2,'known','小李',1000),(3,'stranger',NULL,1000);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO clusters(id,person_id,centroid,best_face_path,best_quality,first_seen,last_seen,hits,last_hit_at,prompted_at) \
             VALUES(1,1,?,?,0.82,1000,5000,3,5000,5000)",
            rusqlite::params![emb_blob(0), face_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO clusters(id,person_id,centroid,best_face_path,best_quality,first_seen,last_seen,hits,last_hit_at,prompted_at) \
             VALUES(2,2,?,NULL,0.9,900,4000,12,4000,NULL)",
            rusqlite::params![emb_blob(2)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO clusters(id,person_id,centroid,best_face_path,best_quality,first_seen,last_seen,hits,last_hit_at,prompted_at) \
             VALUES(3,3,?,NULL,0.6,2000,3000,1,3000,NULL)",
            rusqlite::params![emb_blob(3)],
        )
        .unwrap();
        // cluster 1: two reps + two embeddings (so split works on the second one)
        conn.execute("INSERT INTO cluster_reps VALUES(1,0,?,0.8)", rusqlite::params![emb_blob(0)]).unwrap();
        conn.execute("INSERT INTO cluster_reps VALUES(1,1,?,0.7)", rusqlite::params![emb_blob(1)]).unwrap();
        conn.execute(
            "INSERT INTO embeddings(id,person_id,cluster_id,vec,source,quality,face_path,created_at) VALUES(1,1,1,?,'cam',0.8,?,1000),(2,1,1,?,'cam',0.7,?,2000)",
            rusqlite::params![emb_blob(0), face_str, emb_blob(1), face_str],
        )
        .unwrap();
        root
    }

    fn cleanup(root: &PathBuf) {
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn validate_person_name_trims_and_rejects_bad_input() {
        assert_eq!(validate_person_name("  小李  ").unwrap(), "小李");
        assert!(validate_person_name("").is_err());
        assert!(validate_person_name("   ").is_err());
        assert!(validate_person_name(&"长".repeat(33)).is_err());
        assert_eq!(validate_person_name(&"a".repeat(32)).unwrap().len(), 32);
        assert!(validate_person_name("坏\n名字").is_err());
        assert!(validate_person_name("tab\tname").is_err());
    }

    #[test]
    fn list_people_lists_cards_sorted_and_masks_paths() {
        let root = fixture("list");
        let st = AppState::new(root.clone());
        let p = list_people_impl(&st);
        assert!(p.available, "{:?}", p.error);
        assert!(!p.owner.registered);
        assert_eq!(p.people.len(), 3);
        // kind priority: known before stranger; stranger order by last_seen desc
        assert_eq!(p.people[0].kind, "known");
        assert_eq!(p.people[0].name.as_deref(), Some("小李"));
        assert_eq!(p.people[1].person_id, 1);
        assert_eq!(p.people[2].person_id, 3);
        let c1 = &p.people[1];
        assert_eq!(c1.hits, 3);
        assert_eq!(c1.embeddings_count, 2);
        assert_eq!(c1.recent_embedding_id, Some(2));
        assert!(c1.best_face_path.as_deref().unwrap().ends_with("data/identity/faces/s1.jpg"));
        cleanup(&root);
    }

    #[test]
    fn list_people_reads_owner_from_templates() {
        let root = fixture("owner");
        let st = AppState::new(root.clone());
        let file = TemplateFile {
            templates: vec![
                TemplateEntry { name: "Alec".into(), kind: "owner".into(), variant: "base".into(), emb: vec![1.0; EMBED_DIM], cluster_id: None, person_id: None, embedding_id: None },
                TemplateEntry { name: "Alec".into(), kind: "owner".into(), variant: "gamma_0.75".into(), emb: vec![1.0; EMBED_DIM], cluster_id: None, person_id: None, embedding_id: None },
            ],
        };
        save_template_file(&root.join("data/identity/templates.json"), &file).unwrap();
        let p = list_people_impl(&st);
        assert!(p.owner.registered);
        assert_eq!(p.owner.name.as_deref(), Some("Alec"));
        assert_eq!(p.owner.templates_count, 2);
        cleanup(&root);
    }

    #[test]
    fn mark_person_name_updates_db_writes_templates_and_matches() {
        let root = fixture("markname");
        let st = AppState::new(root.clone());
        let res = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: Some("  小王 ".into()), kind: Some("family".into()), embedding_id: None },
        )
        .unwrap();
        assert!(res.ok);
        assert_eq!(res.name.as_deref(), Some("小王"));
        assert_eq!(res.templates_added, 2);

        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        let (kind, name): (String, Option<String>) = conn
            .query_row("SELECT kind, name FROM persons WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(kind, "family");
        assert_eq!(name.as_deref(), Some("小王"));
        drop(conn);

        let file = load_template_file(&root.join("data/identity/templates.json")).unwrap();
        assert_eq!(file.templates.len(), 2);
        assert!(file.templates.iter().all(|t| t.name == "小王" && t.kind == "family"));
        let store = template_store_from_file(&file).unwrap();
        let (n, k, s) = store.best_match(&emb_blob_to_embedding(&emb_blob(0))).unwrap();
        assert_eq!(n, "小王");
        assert_eq!(k, PersonKind::Family);
        assert!(s > 0.99, "similarity {s}");

        let p = list_people_impl(&st);
        let card = p.people.iter().find(|c| c.person_id == 1).unwrap();
        assert_eq!(card.kind, "family");
        assert_eq!(card.templates_count, 2);
        cleanup(&root);
    }

    #[test]
    fn mark_person_name_falls_back_to_centroid_when_no_reps() {
        let root = fixture("centroid");
        let st = AppState::new(root.clone());
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        conn.execute("DELETE FROM cluster_reps WHERE cluster_id=3", []).unwrap();
        drop(conn);
        let res = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 3, cluster_id: 3, action: "name".into(), name: Some("访客甲".into()), kind: Some("guest".into()), embedding_id: None },
        )
        .unwrap();
        assert_eq!(res.templates_added, 1);
        let file = load_template_file(&root.join("data/identity/templates.json")).unwrap();
        assert_eq!(file.templates.len(), 1);
        assert!(file.templates[0].variant.starts_with("mark_"), "{}", file.templates[0].variant);
        cleanup(&root);
    }

    #[test]
    fn mark_owner_twice_dedups_and_keeps_entries() {
        let root = fixture("ownertwice");
        let st = AppState::new(root.clone());
        let tpl_path = root.join("data/identity/templates.json");
        let owner_emb = emb_blob_to_embedding(&emb_blob(20));
        save_template_file(
            &tpl_path,
            &TemplateFile {
                templates: vec![TemplateEntry {
                    name: "Alec".into(),
                    kind: "owner".into(),
                    variant: "base".into(),
                    emb: owner_emb.0.to_vec(),
                    cluster_id: None,
                    person_id: None,
                    embedding_id: None,
                }],
            },
        )
        .unwrap();
        let req = MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: None, kind: Some("owner".into()), embedding_id: None };
        let r1 = mark_person_impl(&st, &req).unwrap();
        assert_eq!(r1.templates_added, 2);
        assert_eq!(r1.templates_total, 3, "旧 owner 条目 + 2 条新模板");
        assert_eq!(r1.templates_skipped, 0);
        assert!(!r1.templates_capped);
        assert!(r1.message.contains("追加 2 条") && r1.message.contains("当前共 3 条"), "{}", r1.message);
        let after_first = fs::read(&tpl_path).unwrap();
        // 同一簇再标一次 owner：余弦去重，0 条追加，成功返回，文件不变
        let r2 = mark_person_impl(&st, &req).unwrap();
        assert!(r2.ok);
        assert_eq!(r2.templates_added, 0);
        assert_eq!(r2.templates_skipped, 2);
        assert_eq!(r2.templates_total, 3);
        assert_eq!(r2.name.as_deref(), Some("Alec"));
        assert_eq!(fs::read(&tpl_path).unwrap(), after_first, "去重后模板文件不得变化");
        cleanup(&root);
    }

    #[test]
    fn mark_known_appends_new_rep_on_second_mark() {
        let root = fixture("knownrep");
        let st = AppState::new(root.clone());
        let req = MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: Some("小王".into()), kind: Some("guest".into()), embedding_id: None };
        let r1 = mark_person_impl(&st, &req).unwrap();
        assert_eq!(r1.templates_added, 2);
        // 簇内新增一个更清晰的代表向量（idx 2）
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        conn.execute("INSERT INTO cluster_reps VALUES(1,2,?,0.95)", rusqlite::params![emb_blob(7)]).unwrap();
        drop(conn);
        let r2 = mark_person_impl(&st, &req).unwrap();
        assert_eq!(r2.templates_added, 1, "只追加新向量");
        assert_eq!(r2.templates_skipped, 2, "已有两条被去重跳过");
        assert_eq!(r2.templates_total, 3);
        let file = load_template_file(&root.join("data/identity/templates.json")).unwrap();
        assert_eq!(file.templates.len(), 3);
        assert!(file.templates.iter().all(|t| t.name == "小王" && t.kind == "guest"));
        let variants: std::collections::HashSet<&str> = file.templates.iter().map(|t| t.variant.as_str()).collect();
        assert_eq!(variants.len(), 3, "variant 必须唯一: {variants:?}");
        cleanup(&root);
    }

    #[test]
    fn mark_respects_template_cap_per_identity() {
        let root = fixture("tplcap");
        let st = AppState::new(root.clone());
        let tpl_path = root.join("data/identity/templates.json");
        // 该身份（family「小王」）已有 24 条（上限），向量都与簇代表正交
        let mut templates: Vec<TemplateEntry> = (0..TEMPLATE_CAP_PER_IDENTITY)
            .map(|i| TemplateEntry {
                name: "小王".into(),
                kind: "family".into(),
                variant: format!("enroll_{i}"),
                emb: emb_blob_to_embedding(&emb_blob(100 + i)).0.to_vec(),
                cluster_id: None, person_id: None, embedding_id: None,
            })
            .collect();
        templates.push(TemplateEntry { name: "别人".into(), kind: "known".into(), variant: "base".into(), emb: emb_blob_to_embedding(&emb_blob(300)).0.to_vec(), cluster_id: None, person_id: None, embedding_id: None});
        save_template_file(&tpl_path, &TemplateFile { templates }).unwrap();
        let before = fs::read(&tpl_path).unwrap();
        let res = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: Some("小王".into()), kind: Some("family".into()), embedding_id: None },
        )
        .unwrap();
        assert!(res.ok, "达上限也要成功返回");
        assert_eq!(res.templates_added, 0);
        assert_eq!(res.templates_skipped, 2);
        assert_eq!(res.templates_total, TEMPLATE_CAP_PER_IDENTITY as u32);
        assert!(res.templates_capped);
        assert!(res.message.contains("已达上限"), "{}", res.message);
        assert_eq!(fs::read(&tpl_path).unwrap(), before, "达上限不得改动模板文件");
        // 上限内仍可继续追加：腾出 1 个位置 → 追加 1 条，第 2 条因达上限跳过
        let mut file = load_template_file(&tpl_path).unwrap();
        file.templates.retain(|t| !(t.name == "小王" && t.variant == "enroll_2"));
        save_template_file(&tpl_path, &file).unwrap();
        let res2 = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: Some("小王".into()), kind: Some("family".into()), embedding_id: None },
        )
        .unwrap();
        assert_eq!(res2.templates_added, 1);
        assert_eq!(res2.templates_skipped, 1);
        assert_eq!(res2.templates_total, TEMPLATE_CAP_PER_IDENTITY as u32);
        assert!(res2.templates_capped, "加满后应标记 cap");
        cleanup(&root);
    }

    #[test]
    fn mark_rollback_restores_templates_bytes_and_persons() {
        // 回读校验失败 → 模板文件字节与 persons 行都必须恢复原状
        let root = fixture("rollback_verify");
        let st = AppState::new(root.clone());
        let tpl_path = root.join("data/identity/templates.json");
        // 已有 owner 模板，其向量与簇代表完全相同：标为 known 时 best_match 命中的是 owner → 校验失败
        let dup = emb_blob_to_embedding(&emb_blob(0));
        save_template_file(
            &tpl_path,
            &TemplateFile {
                templates: vec![TemplateEntry { name: "Alec".into(), kind: "owner".into(), variant: "base".into(), emb: dup.0.to_vec(), cluster_id: None, person_id: None, embedding_id: None }],
            },
        )
        .unwrap();
        let before = fs::read(&tpl_path).unwrap();
        let err = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: Some("小王".into()), kind: Some("guest".into()), embedding_id: None },
        )
        .unwrap_err();
        assert!(err.contains("未能命中预期身份"), "{err}");
        assert_eq!(fs::read(&tpl_path).unwrap(), before, "模板文件必须字节级恢复");
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        let (kind, name): (String, Option<String>) = conn
            .query_row("SELECT kind, name FROM persons WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(kind, "stranger");
        assert!(name.is_none());
        cleanup(&root);
    }

    #[test]
    fn collect_cluster_embeddings_sorts_by_quality_desc() {
        let root = fixture("qsort");
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        // 质量与 idx 顺序相反：idx0 差、idx1 好
        conn.execute("UPDATE cluster_reps SET quality=0.2 WHERE cluster_id=1 AND idx=0", []).unwrap();
        conn.execute("UPDATE cluster_reps SET quality=0.9 WHERE cluster_id=1 AND idx=1", []).unwrap();
        let reps = collect_cluster_embeddings(&conn, 1).unwrap();
        assert_eq!(reps.len(), 2);
        assert!((reps[0].1 - 0.9).abs() < 1e-6, "最高质量的代表向量必须排第一: {:?}", reps.iter().map(|r| r.1).collect::<Vec<_>>());
        assert!((reps[1].1 - 0.2).abs() < 1e-6);
        assert_eq!(reps[0].0.cosine(&emb_blob_to_embedding(&emb_blob(1))), 1.0, "第一条应是 idx=1 的向量");
        drop(conn);
        cleanup(&root);
    }

    #[test]
    fn mark_person_ignore_and_block_update_kind_idempotently() {
        let root = fixture("ignoreblock");
        let st = AppState::new(root.clone());
        let r1 = mark_person_impl(&st, &MarkPersonReq { person_id: 1, cluster_id: 1, action: "ignore".into(), ..Default::default() }).unwrap();
        assert!(r1.ok);
        let r2 = mark_person_impl(&st, &MarkPersonReq { person_id: 1, cluster_id: 1, action: "ignore".into(), ..Default::default() }).unwrap();
        assert!(r2.ok, "ignore must be idempotent");
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        let kind: String = conn.query_row("SELECT kind FROM persons WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(kind, "ignored");
        let r3 = mark_person_impl(&st, &MarkPersonReq { person_id: 1, cluster_id: 1, action: "block".into(), ..Default::default() }).unwrap();
        assert!(r3.ok);
        let kind: String = conn.query_row("SELECT kind FROM persons WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(kind, "blocked");
        cleanup(&root);
    }

    #[test]
    fn mark_person_split_moves_embedding_to_new_cluster() {
        let root = fixture("split");
        let st = AppState::new(root.clone());
        let res = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 1, cluster_id: 1, action: "split".into(), embedding_id: Some(2), ..Default::default() },
        )
        .unwrap();
        let new_cid = res.new_cluster_id.unwrap();
        let new_pid = res.new_person_id.unwrap();
        assert_eq!(res.cluster_id, Some(1));
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        let cid: i64 = conn.query_row("SELECT cluster_id FROM embeddings WHERE id=2", [], |r| r.get(0)).unwrap();
        assert_eq!(cid, new_cid);
        let kind: String = conn.query_row("SELECT kind FROM persons WHERE id=?", rusqlite::params![new_pid], |r| r.get(0)).unwrap();
        assert_eq!(kind, "stranger");
        let hits: i64 = conn.query_row("SELECT hits FROM clusters WHERE id=?", rusqlite::params![new_cid], |r| r.get(0)).unwrap();
        assert_eq!(hits, 1);
        // old cluster keeps the remaining rep and one embedding
        let remaining: i64 = conn.query_row("SELECT COUNT(*) FROM embeddings WHERE cluster_id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(remaining, 1);
        // splitting a foreign embedding must fail cleanly
        let bad = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 1, cluster_id: 1, action: "split".into(), embedding_id: Some(999), ..Default::default() },
        );
        assert!(bad.is_err());
        cleanup(&root);
    }

    #[test]
    fn mark_person_rejects_bad_targets_and_actions() {
        let root = fixture("bad");
        let st = AppState::new(root.clone());
        assert!(mark_person_impl(&st, &MarkPersonReq { person_id: 99, cluster_id: 1, action: "ignore".into(), ..Default::default() }).is_err());
        assert!(mark_person_impl(&st, &MarkPersonReq { person_id: 1, cluster_id: 2, action: "ignore".into(), ..Default::default() }).is_err());
        assert!(mark_person_impl(&st, &MarkPersonReq { person_id: 1, cluster_id: 1, action: "explode".into(), ..Default::default() }).is_err());
        assert!(mark_person_impl(&st, &MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: Some("".into()), ..Default::default() }).is_err());
        assert!(mark_person_impl(&st, &MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: Some("好".into()), kind: Some("alien".into()), ..Default::default() }).is_err());
        cleanup(&root);
    }

    #[test]
    fn mark_person_rolls_back_when_template_write_fails() {
        let root = fixture("rollback");
        // identity.store points into a path whose parent is a regular file -> save fails
        let cfg = format!("{BASE_CONFIG}identity:\n  store: 'data/identity/blocked/templates.json'\n");
        fs::write(root.join("config.yaml"), cfg).unwrap();
        fs::write(root.join("data/identity/blocked"), b"not a dir").unwrap();
        let st = AppState::new(root.clone());
        let err = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: Some("小王".into()), kind: Some("guest".into()), embedding_id: None },
        )
        .unwrap_err();
        assert!(err.contains("回滚"), "{err}");
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        let (kind, name): (String, Option<String>) = conn
            .query_row("SELECT kind, name FROM persons WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(kind, "stranger", "mark must be rolled back");
        assert!(name.is_none());
        cleanup(&root);
    }

    #[test]
    fn mark_person_owner_appends_owner_templates_and_keeps_existing() {
        let root = fixture("markowner");
        let st = AppState::new(root.clone());
        let tpl_path = root.join("data/identity/templates.json");
        let owner_emb = emb_blob_to_embedding(&emb_blob(20));
        save_template_file(
            &tpl_path,
            &TemplateFile {
                templates: vec![TemplateEntry {
                    name: "Alec".into(),
                    kind: "owner".into(),
                    variant: "base".into(),
                    emb: owner_emb.0.to_vec(),
                    cluster_id: None,
                    person_id: None,
                    embedding_id: None,
                }],
            },
        )
        .unwrap();
        let res = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: None, kind: Some("owner".into()), embedding_id: None },
        )
        .unwrap();
        assert!(res.ok);
        assert_eq!(res.templates_added, 2);
        assert_eq!(res.name.as_deref(), Some("Alec"), "owner 称呼沿用现有 owner 模板名");
        let saved = load_template_file(&tpl_path).unwrap();
        assert_eq!(saved.templates.len(), 3, "原 owner 模板必须保留（追加而非覆盖）");
        assert_eq!(saved.templates.iter().filter(|t| t.kind == "owner" && t.name == "Alec").count(), 3);
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        let (kind, name): (String, Option<String>) = conn
            .query_row("SELECT kind, name FROM persons WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(kind, "owner");
        assert_eq!(name.as_deref(), Some("Alec"));
        drop(conn);
        let store = template_store_from_file(&saved).unwrap();
        let (n, k, s) = store.best_match(&emb_blob_to_embedding(&emb_blob(0))).unwrap();
        assert_eq!(n, "Alec");
        assert_eq!(k, PersonKind::Owner);
        assert!(s > 0.99, "sim {s}");
        cleanup(&root);
    }

    #[test]
    fn mark_known_appends_without_deleting_and_dedups() {
        let root = fixture("knownappend");
        let st = AppState::new(root.clone());
        let tpl_path = root.join("data/identity/templates.json");
        let old = emb_blob_to_embedding(&emb_blob(21));
        save_template_file(
            &tpl_path,
            &TemplateFile {
                templates: vec![TemplateEntry {
                    name: "小王".into(),
                    kind: "family".into(),
                    variant: "base".into(),
                    emb: old.0.to_vec(),
                    cluster_id: None,
                    person_id: None,
                    embedding_id: None,
                }],
            },
        )
        .unwrap();
        let res = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: Some("小王".into()), kind: Some("family".into()), embedding_id: None },
        )
        .unwrap();
        assert_eq!(res.templates_added, 2);
        let saved = load_template_file(&tpl_path).unwrap();
        assert_eq!(saved.templates.len(), 3, "同名旧模板不得被删除");
        assert!(saved.templates.iter().any(|t| t.name == "小王" && t.variant == "base"), "原始条目保留");
        // 同一簇再次标记：已有向量被余弦去重跳过，不再重复追加
        let res2 = mark_person_impl(
            &st,
            &MarkPersonReq { person_id: 1, cluster_id: 1, action: "name".into(), name: Some("小王".into()), kind: Some("family".into()), embedding_id: None },
        )
        .unwrap();
        assert!(res2.ok, "去重后无可追加也必须成功返回");
        assert_eq!(res2.templates_added, 0, "重复标记不得重复追加");
        let saved2 = load_template_file(&tpl_path).unwrap();
        assert_eq!(saved2.templates.len(), 3, "模板总数不变");
        cleanup(&root);
    }

    #[test]
    fn get_settings_masks_credentials_and_reads_passthrough_sections() {
        let root = fixture("getsettings");
        let st = AppState::new(root.clone());
        let s = get_settings_impl(&st).unwrap();
        assert!(s.config_loaded);
        assert_eq!(s.notify.channel, "wecom_bot");
        assert_eq!(s.notify.channels, vec!["wecom_bot".to_string()]);
        assert!(s.notify.wecom_bot.webhook_set);
        assert!(s.notify.wecom_bot.webhook_masked.contains("key=***"), "{}", s.notify.wecom_bot.webhook_masked);
        assert!(!s.notify.wecom_bot.webhook_masked.contains("SECRETKEY123"));
        assert!(s.heartbeat.url_set);
        assert!(!s.heartbeat.url_masked.contains("uuid-token-xyz"), "{}", s.heartbeat.url_masked);
        assert_eq!(s.heartbeat.url_masked, "https://hc-ping.com/***");
        assert_eq!(s.heartbeat.interval_minutes, 15);
        let cam = s.camera.source.unwrap();
        assert!(cam.contains("user:***@192.168.1.64"), "{cam}");
        assert!(!cam.contains("pass"));
        assert_eq!(s.snapshot.keep_days, 14);
        assert_eq!(s.record.pre_roll_seconds, 5);
        assert_eq!(s.record.max_seconds, 240);
        assert_eq!(s.voice.text, "测试播报");
        assert_eq!(s.voice.volume_mode, "session");
        assert!(!s.voice.enabled);
        assert!((s.storage.max_total_gb - 20.0).abs() < 1e-6);
        cleanup(&root);
    }

    #[test]
    fn mask_url_helpers_hide_tokens() {
        assert_eq!(mask_url("https://hc-ping.com/uuid-123/fail"), "https://hc-ping.com/***/***");
        assert_eq!(mask_url("https://example.com/ping?token=abc&x=1"), "https://example.com/***?token=***&x=***");
        assert_eq!(mask_url("https://example.com"), "https://example.com");
        assert_eq!(mask_url(""), "");
        assert_eq!(mask_camera_source("rtsp://user:pass@192.168.1.64:554/Streaming/Channels/101"), "rtsp://user:***@192.168.1.64:554/Streaming/Channels/101");
        assert_eq!(mask_camera_source("device:0"), "device:0");
        assert_eq!(mask_camera_source(""), "");
    }

    #[test]
    fn save_settings_minimal_increment_and_masked_values_do_not_overwrite() {
        let root = fixture("save");
        let main_before = fs::read_to_string(root.join("config.yaml")).unwrap();
        fs::write(
            root.join("config.local.yaml"),
            "# keep me\ncamera:\n  width: 1280\n  height: 720\nnotify:\n  wecom_bot:\n    webhook: 'https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=REALKEY0001'\n",
        )
        .unwrap();
        let st = AppState::new(root.clone());
        let patch = SettingsPatch {
            notify_wecom_webhook: Some("https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=***".into()),
            snapshot_keep_days: Some(20),
            vision_threshold_high: Some(0.55),
            voice_volume_mode: Some("off".into()),
            ..Default::default()
        };
        let after = save_settings_impl(&st, &patch).unwrap();
        assert_eq!(after.snapshot.keep_days, 20);
        assert!((after.vision.threshold_high - 0.55).abs() < 1e-4);
        assert_eq!(after.voice.volume_mode, "off");
        // real credential preserved
        let local_text = fs::read_to_string(root.join("config.local.yaml")).unwrap();
        assert!(local_text.contains("REALKEY0001"), "masked input must not overwrite: {local_text}");
        assert!(!local_text.contains("key=***"), "masked value must not be written");
        let doc = serde_yaml::from_str::<Value>(&local_text).unwrap();
        assert_eq!(doc["camera"]["width"].as_i64(), Some(1280), "unrelated local keys kept");
        assert_eq!(doc["camera"]["height"].as_i64(), Some(720));
        assert_eq!(doc["snapshot"]["keep_days"].as_i64(), Some(20));
        assert!(doc["vision"]["thresholds"]["high"].as_f64().unwrap() > 0.54);
        assert!(doc.get("storage").is_none(), "untouched keys not added");
        assert_eq!(fs::read_to_string(root.join("config.yaml")).unwrap(), main_before, "main config untouched");
        cleanup(&root);
    }

    #[test]
    fn t3s_save_settings_camera_source_rejects_mask_preserves_file() {
        let root = fixture("t3s_cam_mask");
        let local = root.join("config.local.yaml");
        let original = b"# existing bytes
camera:
  width: 1280
".to_vec();
        fs::write(&local, &original).unwrap();
        let st = AppState::new(root.clone());
        let masked = SettingsPatch { camera_source: Some("rtsp://u:***@h/x".into()), ..Default::default() };
        let err = save_settings_impl(&st, &masked).unwrap_err();
        assert_eq!(err, "摄像头地址包含掩码 ***，请粘贴完整地址（含完整密码）后再保存");
        assert_eq!(fs::read(&local).unwrap(), original, "拒绝时 config.local.yaml 字节不得改变");

        let full_url = "rtsp://u:FullPass99@192.168.1.50:554/live?foo=bar";
        let saved = save_settings_impl(&st, &SettingsPatch { camera_source: Some(full_url.into()), ..Default::default() }).unwrap();
        assert!(saved.camera.source.as_deref().unwrap_or("").contains("u:***@192.168.1.50:554"));
        assert!(!serde_json::to_string(&saved).unwrap().contains("FullPass99"));
        let local_doc: Value = serde_yaml::from_slice(&fs::read(&local).unwrap()).unwrap();
        assert_eq!(local_doc["camera"]["source"].as_str(), Some(full_url));
        assert_eq!(local_doc["camera"]["width"].as_i64(), Some(1280));

        let cleared = save_settings_impl(&st, &SettingsPatch { camera_source: Some("".into()), ..Default::default() }).unwrap();
        assert!(cleared.camera.source.is_none(), "空字符串仍应合法清空 camera_source");
        cleanup(&root);
    }

    #[test]
    fn t3s_notify_tool_output_redacts_webhook_token_and_password() {
        let mut cfg = AppConfig::default();
        cfg.notify.webhook.url = "https://hook.example.com/cb?token=PreviewTok999".into();
        let raw = ToolOutput {
            code: 0,
            stdout: "目标: https://hook.example.com/cb?token=PreviewTok999\n".into(),
            stderr: "request failed for rtsp://cam:PreviewPass888@h/ch".into(),
        };
        let clean = redact_notify_tool_output(&raw, Some(&cfg));
        assert!(!clean.stdout.contains("PreviewTok999") && !clean.stderr.contains("PreviewPass888"), "{clean:?}");
        assert!(clean.stdout.contains("token=***") && clean.stderr.contains("cam:***@"), "{clean:?}");
    }

    #[test]
    fn save_settings_rejects_invalid_patch_without_writing() {
        let root = fixture("badpatch");
        let st = AppState::new(root.clone());
        let local = root.join("config.local.yaml");
        let bad_patches = vec![
            SettingsPatch { snapshot_keep_days: Some(0), ..Default::default() },
            SettingsPatch { snapshot_keep_days: Some(366), ..Default::default() },
            SettingsPatch { storage_max_total_gb: Some(0.5), ..Default::default() },
            SettingsPatch { record_pre_roll_seconds: Some(31), ..Default::default() },
            SettingsPatch { record_max_seconds: Some(9), ..Default::default() },
            SettingsPatch { vision_threshold_high: Some(1.0), ..Default::default() },
            SettingsPatch { vision_threshold_low: Some(0.0), ..Default::default() },
            SettingsPatch { vision_threshold_cluster: Some(2.0), ..Default::default() },
            SettingsPatch { vision_prompt_after_hits: Some(0), ..Default::default() },
            SettingsPatch { vision_prompt_after_hits: Some(21), ..Default::default() },
            SettingsPatch { voice_cooldown_seconds: Some(601), ..Default::default() },
            SettingsPatch { voice_volume: Some(1.5), ..Default::default() },
            SettingsPatch { voice_volume: Some(-0.01), ..Default::default() },
            SettingsPatch { voice_volume: Some(f64::NAN), ..Default::default() },
            SettingsPatch { voice_volume_mode: Some("loud".into()), ..Default::default() },
            SettingsPatch { voice_text: Some("".into()), ..Default::default() },
            SettingsPatch { heartbeat_interval_minutes: Some(0), ..Default::default() },
            SettingsPatch { notify_channel: Some("sms".into()), ..Default::default() },
            SettingsPatch { camera_index: Some(65), ..Default::default() },
            SettingsPatch { notify_wecom_webhook: Some("ftp://bad".into()), ..Default::default() },
            // low > high against existing config (default high 0.42)
            SettingsPatch { vision_threshold_low: Some(0.6), ..Default::default() },
        ];
        for (i, p) in bad_patches.iter().enumerate() {
            assert!(save_settings_impl(&st, p).is_err(), "patch #{i} should be rejected");
        }
        assert!(!local.exists(), "invalid patches must not write config.local.yaml");
        cleanup(&root);
    }

    #[test]
    fn save_settings_valid_then_reload_roundtrip() {
        let root = fixture("roundtrip");
        let st = AppState::new(root.clone());
        let patch = SettingsPatch {
            notify_wecom_send_video: Some(false),
            notify_wecom_events: Some(false),
            camera_source: Some("".into()),
            storage_max_total_gb: Some(50.0),
            record_pre_roll_seconds: Some(10),
            record_max_seconds: Some(420),
            vision_low_light_enabled: Some(false),
            vision_threshold_low: Some(0.25),
            vision_threshold_cluster: Some(0.48),
            vision_prompt_after_hits: Some(5),
            voice_enabled: Some(true),
            voice_text: Some("  欢迎回家  ".into()),
            voice_cooldown_seconds: Some(90),
            voice_volume: Some(0.6),
            heartbeat_interval_minutes: Some(45),
            camera_index: Some(2),
            ..Default::default()
        };
        let saved = save_settings_impl(&st, &patch).unwrap();
        assert!(!saved.notify.wecom_bot.send_video);
        assert!(!saved.notify.wecom_bot.events);
        assert!(saved.camera.source.is_none());
        assert_eq!(saved.camera.index, 2);
        assert!((saved.storage.max_total_gb - 50.0).abs() < 1e-6);
        assert_eq!(saved.record.pre_roll_seconds, 10);
        assert_eq!(saved.record.max_seconds, 420);
        assert!(!saved.vision.low_light_enabled);
        assert!((saved.vision.threshold_low - 0.25).abs() < 1e-4);
        assert!((saved.vision.threshold_cluster - 0.48).abs() < 1e-4);
        assert_eq!(saved.vision.prompt_after_hits, 5);
        assert!(saved.voice.enabled);
        assert_eq!(saved.voice.text, "欢迎回家");
        assert_eq!(saved.voice.cooldown_seconds, 90);
        assert!((saved.voice.volume - 0.6).abs() < 1e-6);
        assert_eq!(saved.heartbeat.interval_minutes, 45);
        // fresh load from disk must parse cleanly
        let cfg = load_config_with_root(&root.join("config.yaml"), Some(&root)).unwrap();
        assert_eq!(cfg.record.as_ref().unwrap().get("max_seconds").and_then(|v| v.as_u64()), Some(420));
        assert_eq!(cfg.heartbeat.as_ref().unwrap().get("interval_minutes").and_then(|v| v.as_u64()), Some(45));
        // secret update via valid URL works
        let saved2 = save_settings_impl(&st, &SettingsPatch { notify_wecom_webhook: Some("https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=NEWKEY999".into()), ..Default::default() }).unwrap();
        assert!(saved2.notify.wecom_bot.webhook_masked.contains("key=***"));
        let local_text = fs::read_to_string(root.join("config.local.yaml")).unwrap();
        assert!(local_text.contains("NEWKEY999"));
        cleanup(&root);
    }

    #[test]
    fn cli_arg_builders_include_send_and_mode_flags() {
        let a = notify_test_args("C:/cfg/config.yaml", "C:/root", "wecom_bot", false);
        assert_eq!(a[0], "--config");
        assert!(a.contains(&"notify".to_string()) && a.contains(&"wecom_bot".to_string()));
        assert!(!a.contains(&"--send".to_string()));
        let b = notify_test_args("C:/cfg/config.yaml", "C:/root", "wecom_bot", true);
        assert_eq!(b.last().map(|s| s.as_str()), Some("--send"));
        let s = agent_start_args("C:/root", "C:/root/config.yaml");
        assert_eq!(s, vec!["start", "--root", "C:/root", "--config", "C:/root/config.yaml"]);
        let t = agent_stop_args("C:/root", "C:/root/config.yaml");
        assert_eq!(t[0], "stop");
        assert!(t.contains(&"--config".to_string()));
        assert_eq!(autostart_args(None, None), vec!["autostart", "--status", "--json"]);
        assert_eq!(autostart_args(Some(true), None), vec!["autostart", "--enable", "--json"]);
        assert_eq!(autostart_args(Some(false), None), vec!["autostart", "--disable", "--json"]);
        assert_eq!(
            autostart_args(Some(true), Some("cmd x")),
            vec!["autostart", "--enable", "--command", "cmd x", "--json"]
        );
    }

    #[test]
    fn parse_autostart_json_handles_status_and_actions() {
        let st = parse_autostart_json(r#"{"ok":true,"enabled":true,"key":"HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run","value_name":"room-watch","command":"C:/rw-aux.exe"}"#).unwrap();
        assert!(st.ok && st.enabled);
        assert_eq!(st.value_name.as_deref(), Some("room-watch"));
        assert!(st.message.contains("已开启"));
        let en = parse_autostart_json(r#"{"ok":true,"action":"enable","key":"HKCU\\Run","value_name":"room-watch","command":"x"}"#).unwrap();
        assert!(en.enabled && en.message.contains("已开启"));
        let dis = parse_autostart_json(r#"{"ok":true,"action":"disable","removed":true}"#).unwrap();
        assert!(!dis.enabled && dis.message.contains("已关闭"));
        assert!(parse_autostart_json("not json").is_err());
        // missing tool -> readable failure, no panic
        let root = temp_root("notool");
        let s = AppState::new(root.clone()).with_tool_dir(root.join("no-such-dir"));
        let r = autostart_status_impl(&s);
        assert!(!r.ok && r.error.is_some());
        cleanup(&root);
    }

    #[test]
    fn settings_page_helpers_keep_passthrough_defaults() {
        let root = temp_root("minimal");
        fs::write(root.join("config.yaml"), "camera:\n  index: 0\n").unwrap();
        let st = AppState::new(root.clone());
        let s = get_settings_impl(&st).unwrap();
        assert_eq!(s.snapshot.keep_days, 30);
        assert_eq!(s.record.pre_roll_seconds, 8);
        assert_eq!(s.record.max_seconds, 300);
        assert_eq!(s.voice.cooldown_seconds, 60);
        assert_eq!(s.voice.volume_mode, "off");
        assert_eq!(s.heartbeat.interval_minutes, 30);
        assert!(!s.notify.wecom_bot.webhook_set);
        assert_eq!(s.notify.wecom_bot.webhook_masked, "");
        assert!(!s.heartbeat.url_set);
        cleanup(&root);
    }

    // ---- P3b 既有 4 项测试迁移到 lib（保持既有 136 项不丢） ----

    #[test]
    fn video_media_state_requires_ready_and_never_stuck_pending_on_stale_recording() {
        let root = temp_root("vms3");
        let st = AppState::new(root.clone());
        let dir = root.join("data/captures/2026-12-27");
        fs::create_dir_all(&dir).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(120);

        // 1. .ready + 非空 mp4（即使有陈旧 .recording 也以 .ready 优先可播）
        let a = dir.join("a.mp4");
        fs::write(&a, b"mp4-a").unwrap();
        fs::write(sidecar_path(&a, ".ready"), b"ok").unwrap();
        fs::write(sidecar_path(&a, ".recording"), b"old").unwrap();
        let a_rec = sidecar_path(&a, ".recording");
        std::fs::File::options().write(true).open(&a_rec).unwrap().set_modified(old).unwrap();
        assert_eq!(video_media_state(&st, &a.to_string_lossy()), (Some(a.to_string_lossy().replace('\\', "/")), false));

        // 2. 无 .ready、.recording 新鲜 → 生成中 (None, true)
        let b = dir.join("b.mp4");
        fs::write(&b, b"mp4-b").unwrap();
        fs::write(sidecar_path(&b, ".recording"), b"recording now").unwrap();
        assert_eq!(video_media_state(&st, &b.to_string_lossy()), (None, true));

        // 3. 只有非空 mp4 无 .ready → 不可播也不显示生成中
        let c = dir.join("c.mp4");
        fs::write(&c, b"mp4-c-no-ready").unwrap();
        assert_eq!(video_media_state(&st, &c.to_string_lossy()), (None, false));

        // 4. 陈旧 .recording (>60s) 无 .ready → 不可播也不永久显示生成中
        let d = dir.join("d.mp4");
        fs::write(&d, b"mp4-d-stale").unwrap();
        fs::write(sidecar_path(&d, ".recording"), b"stale").unwrap();
        let d_rec = sidecar_path(&d, ".recording");
        std::fs::File::options().write(true).open(&d_rec).unwrap().set_modified(old).unwrap();
        assert_eq!(video_media_state(&st, &d.to_string_lossy()), (None, false));
        cleanup(&root);
    }

    #[test]
    fn custom_configured_paths_unify_events_captures_whitelist_and_cleanup() {
        let root = temp_root("cfg_paths_unified");
        fs::write(root.join("config.yaml"), r#"snapshot:
  dir: custom_shots
outbox:
  database: var/db/custom.db
"#).unwrap();
        fs::write(root.join("config.local.yaml"), r#"notify:
  send_video: false
"#).unwrap();
        let st = AppState::new(root.clone());
        let day_dir = root.join("custom_shots/2026-12-27");
        fs::create_dir_all(&day_dir).unwrap();
        let jpg = day_dir.join("120530_123_0001.jpg");
        fs::write(&jpg, b"jpeg-bytes").unwrap();
        let custom_db = root.join("var/db/custom.db");
        fs::create_dir_all(custom_db.parent().unwrap()).unwrap();
        let db = rw_core::Db::open(&custom_db).unwrap();
        let jpg_str = jpg.to_string_lossy().to_string();
        db.with_conn(|c| {
            c.execute("INSERT INTO events(id,ts_ms,kind,label,snapshot_path) VALUES(77,1700000000123,'stranger_enter','陌生人',?1)", rusqlite::params![jpg_str]).unwrap();
            Ok(())
        }).unwrap();
        drop(db);

        let caps = list_captures_impl(&st, 100).unwrap();
        assert_eq!(caps.len(), 1, "相册必须扫描自定义 snapshot.dir");
        assert_eq!(caps[0].items[0].time, "120530_123_0001");

        let events = list_events_impl(&st, 10, 0).unwrap();
        assert_eq!(events.len(), 1, "事件列表必须读自定义 outbox.database");
        assert_eq!(events[0].id, 77);
        assert!(events[0].snapshot_path.is_some(), "自定义目录媒体应通过 safe_media 白名单");
        assert!(st.safe_media(&jpg_str).is_some());

        assert_eq!(st.captures_dir(), root.join("custom_shots"));
        assert_eq!(st.outbox_db(), custom_db);
        let allowed = st.allowed_media_dirs();
        assert!(allowed.contains(&root.join("data/captures")) && allowed.contains(&root.join("custom_shots")) && allowed.contains(&root.join("data/identity")));
        assert_eq!(allowed.len(), 3);

        let prev = rw_core::retention::preview_manual(&root, &[77], crate::now_ms()).unwrap();
        assert_eq!(prev.found_events, 1);
        assert_eq!(prev.photo_count, 1);
        assert_eq!(crate::storage_ops::list_event_ids_impl(&st, None, None).unwrap(), vec![77]);
        let stats = crate::storage_ops::get_storage_stats_impl(&st).unwrap();
        assert_eq!(stats.event_count, 1);
        assert_eq!(stats.jpg_count, 1);
        cleanup(&root);
    }

    #[test]
    fn safe_media_only_allows_captures_and_identity() {
        let root = PathBuf::from("D:/proj");
        let st = AppState::new(root);
        let ok1 = st.safe_media("D:/proj/data/captures/2026-12-26/090000.jpg");
        assert!(ok1.is_some(), "{ok1:?}");
        let ok2 = st.safe_media("data/identity/faces/a.jpg");
        assert!(ok2.is_some(), "{ok2:?}");
        assert!(st.safe_media("D:/proj/var/db/outbox.db").is_none());
        assert!(st.safe_media("D:/proj/data/captures/../../secret.txt").is_none());
        assert!(st.safe_media("D:/other/data/captures/x.jpg").is_none());
        assert!(st.safe_media("").is_none());
        let ok3 = st.safe_media("data/captures/2026-12-26/090000.mp4").unwrap();
        assert!(ok3.ends_with("data/captures/2026-12-26/090000.mp4"));
    }

    #[test]
    fn list_captures_groups_pairs_and_limits_legacy() {
        let root = temp_root("cap");
        let st = AppState::new(root.clone());
        let d1 = root.join("data/captures/2026-12-25");
        let d2 = root.join("data/captures/2026-12-26");
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        fs::write(d1.join("230700.jpg"), b"a").unwrap();
        fs::write(d1.join("230700.mp4"), b"video").unwrap();
        fs::write(d1.join("230700.mp4.ready"), b"bytes=5").unwrap();
        fs::write(d2.join("090510.jpg"), b"bb").unwrap();
        fs::write(d2.join("214208.jpg"), b"ccc").unwrap();
        fs::write(d2.join("214208.mp4"), b"video2").unwrap();
        fs::write(d2.join("214208.mp4.ready"), b"bytes=6").unwrap();
        fs::write(d2.join("readme.txt"), b"ignore").unwrap();
        fs::create_dir_all(root.join("data/captures/not-a-date")).unwrap();
        let days = list_captures_impl(&st, 100).unwrap();
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].date, "2026-12-26");
        assert_eq!(days[0].items.len(), 2);
        assert_eq!(days[0].items[0].time, "214208");
        assert!(days[0].items[0].mp4.as_deref().unwrap().ends_with("214208.mp4"));
        assert_eq!(days[0].items[0].bytes, 3);
        assert!(days[0].items[1].mp4.is_none());
        assert_eq!(days[1].date, "2026-12-25");
        assert!(days[1].items[0].mp4.is_some());
        let limited = list_captures_impl(&st, 2).unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].items.len(), 2);
        cleanup(&root);
    }

    #[test]
    fn video_sidecar_pending_then_ready_and_legacy_visible() {
        let root = temp_root("vsidecar");
        let st = AppState::new(root.clone());
        let dir = root.join("data/captures/2026-12-26");
        fs::create_dir_all(&dir).unwrap();
        // 未收尾录像：有新鲜 .recording，无 .ready
        fs::write(dir.join("092000.jpg"), b"jpg").unwrap();
        fs::write(dir.join("092000.mp4"), b"partial").unwrap();
        fs::write(dir.join("092000.mp4.recording"), b"started").unwrap();
        // 无 .ready 的裸 mp4（残片或未经收尾标记）：按真实收尾契约不可播、也不显示生成中
        fs::write(dir.join("093000.jpg"), b"jpg2").unwrap();
        fs::write(dir.join("093000.mp4"), b"complete").unwrap();

        let days = list_captures_impl(&st, 100).unwrap();
        assert_eq!(days.len(), 1);
        let items = &days[0].items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].time, "093000");
        assert!(items[0].mp4.is_none(), "无 .ready 的非空 mp4 不再视为可播");
        assert!(!items[0].mp4_pending);
        assert_eq!(items[1].time, "092000");
        assert!(items[1].mp4.is_none(), "未收尾 mp4 不应暴露");
        assert!(items[1].mp4_pending, "新鲜 .recording 应提示录像生成中");

        // 事件接口同样处理
        fs::create_dir_all(root.join("var/db")).unwrap();
        let conn = Connection::open(root.join("var/db/outbox.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE events(id INTEGER PRIMARY KEY AUTOINCREMENT, ts_ms INTEGER NOT NULL, \
             kind TEXT NOT NULL, label TEXT NOT NULL DEFAULT '', person_id INTEGER, cluster_id INTEGER, \
             name TEXT, hits INTEGER NOT NULL DEFAULT 0, snapshot_path TEXT, video_path TEXT, \
             prompt INTEGER NOT NULL DEFAULT 0, meta_json TEXT NOT NULL DEFAULT '{}');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events(ts_ms, kind, label, hits, prompt, snapshot_path, video_path, meta_json) VALUES \
             (1000,'owner_enter','owner',1,0,?1,?2,'{}'), (2000,'owner_enter','owner',1,0,?1,?3,'{}')",
            rusqlite::params![
                dir.join("092000.jpg").to_string_lossy().to_string(),
                dir.join("092000.mp4").to_string_lossy().to_string(),
                dir.join("093000.mp4").to_string_lossy().to_string(),
            ],
        )
        .unwrap();
        drop(conn);
        let rows = list_events_impl(&st, 10, 0).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].ts_ms, 2000);
        assert!(rows[0].video_path.is_none() && !rows[0].video_pending, "无 .ready 事件视频不可播");
        assert_eq!(rows[1].ts_ms, 1000);
        assert!(rows[1].video_path.is_none() && rows[1].video_pending);

        // 收尾：删除 .recording 并写 .ready 后立即可看
        fs::remove_file(dir.join("092000.mp4.recording")).unwrap();
        fs::write(dir.join("092000.mp4.ready"), b"bytes=9").unwrap();
        let rows2 = list_events_impl(&st, 10, 0).unwrap();
        assert!(rows2[1].video_path.is_some() && !rows2[1].video_pending, "{:?}", rows2[1]);
        let days2 = list_captures_impl(&st, 100).unwrap();
        assert!(days2[0].items[1].mp4.is_some() && !days2[0].items[1].mp4_pending);
        cleanup(&root);
    }

    #[cfg(windows)]
    #[test]
    fn run_tool_captures_output_and_enforces_timeout() {
        let echo = run_tool(
            Path::new("cmd.exe"),
            &["/C".to_string(), "echo rw-tool-ok".to_string()],
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(echo.code, 0);
        assert!(echo.stdout.contains("rw-tool-ok"), "stdout={:?}", echo.stdout);
        assert!(echo.stderr.is_empty());

        let t = Instant::now();
        let res = run_tool(
            Path::new("cmd.exe"),
            &["/C".to_string(), "ping -n 30 127.0.0.1 >nul".to_string()],
            Duration::from_millis(400),
        );
        assert!(res.is_err(), "长命令应超时返回");
        assert!(t.elapsed() < Duration::from_secs(3), "超时耗时过长: {:?}", t.elapsed());
    }

    #[test]
    fn list_events_missing_db_is_empty_and_reads_rows_legacy() {
        let root = temp_root("ev");
        let st = AppState::new(root.clone());
        assert!(list_events_impl(&st, 10, 0).unwrap().is_empty());
        fs::create_dir_all(root.join("var/db")).unwrap();
        let db = root.join("var/db/outbox.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE events(id INTEGER PRIMARY KEY AUTOINCREMENT, ts_ms INTEGER NOT NULL, \
             kind TEXT NOT NULL, label TEXT NOT NULL DEFAULT '', person_id INTEGER, cluster_id INTEGER, \
             name TEXT, hits INTEGER NOT NULL DEFAULT 0, snapshot_path TEXT, video_path TEXT, \
             prompt INTEGER NOT NULL DEFAULT 0, meta_json TEXT NOT NULL DEFAULT '{}');",
        )
        .unwrap();
        let snap = root.join("data/captures/2026-12-26/214208.jpg");
        fs::create_dir_all(snap.parent().unwrap()).unwrap();
        fs::write(&snap, b"x").unwrap();
        conn.execute(
            "INSERT INTO events(ts_ms, kind, label, hits, prompt, snapshot_path, meta_json) VALUES \
             (1000,'stranger_enter','stranger',2,0,?1,'{}'), \
             (2000,'stranger_mark_prompt','stranger',3,1,?1,'{}'), \
             (3000,'owner_enter','owner',1,0,'D:/outside/x.jpg','{}')",
            rusqlite::params![snap.to_string_lossy().to_string()],
        )
        .unwrap();
        drop(conn);
        let rows = list_events_impl(&st, 2, 0).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, "owner_enter");
        assert!(rows[0].snapshot_path.is_none(), "outside path must be stripped");
        assert_eq!(rows[1].kind, "stranger_mark_prompt");
        assert!(rows[1].prompt);
        assert!(rows[1].snapshot_path.is_some());
        let page2 = list_events_impl(&st, 2, 2).unwrap();
        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].kind, "stranger_enter");
        cleanup(&root);
    }

    #[test]
    fn t9_clear_heartbeat_placeholder_only_removes_placeholder() {
        let root = temp_root("t9hb");
        let ph = root.join("var").join("state");
        fs::create_dir_all(&ph).unwrap();
        fs::write(ph.join("heartbeat_last.json"), b"{\"ok\":true,\"at_ms\":1}").unwrap();
        assert!(clear_heartbeat_last_placeholder(&root));
        assert!(!ph.join("heartbeat_last.json").exists());
        assert!(!clear_heartbeat_last_placeholder(&root), "第二次无文件返回 false");
        fs::create_dir_all(root.join("data").join("identity")).unwrap();
        fs::write(root.join("data").join("identity").join("templates.json"), b"{}").unwrap();
        assert!(root.join("data").join("identity").join("templates.json").is_file(), "绝不触碰身份/模板文件");
        cleanup(&root);
    }

    #[test]
    fn t9_list_captures_read_dir_error_is_err_but_missing_dir_is_empty() {
        let root = temp_root("t9cap");
        let st = AppState::new(root.clone());
        assert!(list_captures_impl(&st, 100).unwrap().is_empty(), "全新数据根 = 真没有，不误报错误");
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("data").join("captures"), b"not a dir").unwrap();
        let err = list_captures_impl(&st, 100).unwrap_err();
        assert!(err.contains("读取抓拍目录失败"), "{err}");
        cleanup(&root);
    }

    #[test]
    fn t9_patch_clears_heartbeat_url_detects_empty_clear() {
        let updates = vec![
            (vec!["monitor".to_string(), "heartbeat_url".to_string()], serde_yaml::Value::String("  ".into())),
            (vec!["heartbeat".to_string(), "interval_minutes".to_string()], serde_yaml::Value::Number(serde_yaml::Number::from(30u64))),
        ];
        assert!(patch_clears_heartbeat_url(&updates));
        let keep = vec![(vec!["monitor".to_string(), "heartbeat_url".to_string()], serde_yaml::Value::String("https://hc-ping.com/x".into()))];
        assert!(!patch_clears_heartbeat_url(&keep));
        let none: Vec<(Vec<String>, serde_yaml::Value)> = Vec::new();
        assert!(!patch_clears_heartbeat_url(&none));
    }

    #[test]
    fn vision_summary_counts_only_stranger_clusters_legacy() {
        let root = temp_root("vis");
        let st = AppState::new(root.clone());
        let empty = vision_summary_impl(&st);
        assert!(!empty.available);
        assert_eq!(empty.stranger_pending, 0);
        fs::create_dir_all(root.join("var/db")).unwrap();
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE persons(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, name TEXT, created_at INTEGER); \
             CREATE TABLE clusters(id INTEGER PRIMARY KEY, person_id INTEGER NOT NULL, best_face_path TEXT, \
             first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, hits INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO persons VALUES(1,'stranger',NULL,1),(2,'known','小李',2),(3,'stranger',NULL,3); \
             INSERT INTO clusters VALUES(10,1,'D:/x/data/identity/faces/a.jpg',100,200,3),(11,2,NULL,100,300,12),(12,3,NULL,100,400,1);",
        )
        .unwrap();
        drop(conn);
        let sum = vision_summary_impl(&st);
        assert!(sum.available, "{:?}", sum.error);
        assert_eq!(sum.stranger_pending, 2);
        assert_eq!(sum.strangers[0].cluster_id, 12);
        assert_eq!(sum.strangers[1].hits, 3);
        cleanup(&root);
    }

    // ---- F2a 新增：安装模式数据根 / onboarded / 向导命令 ----

    #[test]
    fn resolve_root_installed_mode_uses_localappdata_and_overrides() {
        let base = temp_root("rootmode");
        let install = base.join("install");
        fs::create_dir_all(&install).unwrap();
        let lad = base.join("lad");
        let exe = install.join("rw-app.exe");
        let args: Vec<String> = vec!["rw-app.exe".into()];
        // 无 installed.flag → 便携模式 root = exe 目录
        assert_eq!(
            resolve_root_from_with(&args, None, Some(&exe), Some(lad.to_str().unwrap())).unwrap(),
            install
        );
        // 有 installed.flag → %LOCALAPPDATA%\room-watch
        fs::write(install.join("installed.flag"), b"1").unwrap();
        assert_eq!(
            resolve_root_from_with(&args, None, Some(&exe), Some(lad.to_str().unwrap())).unwrap(),
            lad.join("room-watch")
        );
        // LOCALAPPDATA 空/缺失 → 回落 exe 目录
        assert_eq!(resolve_root_from_with(&args, None, Some(&exe), Some("  ")).unwrap(), install);
        assert_eq!(resolve_root_from_with(&args, None, Some(&exe), None).unwrap(), install);
        // --root / RW_ROOT 优先于安装模式
        let a2 = vec!["rw-app.exe".into(), "--root".into(), "D:/custom".into()];
        assert_eq!(
            resolve_root_from_with(&a2, Some("D:/env"), Some(&exe), Some(lad.to_str().unwrap())).unwrap(),
            PathBuf::from("D:/custom")
        );
        assert_eq!(
            resolve_root_from_with(&args, Some("D:/env"), Some(&exe), Some(lad.to_str().unwrap())).unwrap(),
            PathBuf::from("D:/env")
        );
        cleanup(&base);
    }

    #[test]
    fn installed_default_config_uses_absolute_models_and_parses() {
        let base = temp_root("instcfg");
        let install = base.join("install dir");
        fs::create_dir_all(&install).unwrap();
        fs::write(install.join("installed.flag"), b"1").unwrap();
        let lad = base.join("lad");
        let root = lad.join("room-watch");
        let prefix = install.to_string_lossy().replace('\\', "/");
        // 纯函数渲染：models/ 前缀替换为安装目录绝对路径
        let rendered = render_default_config(DEFAULT_CONFIG_YAML, &installed_model_prefix(&install));
        assert!(rendered.contains(&format!("onnx_model: {prefix}/models/yolov8n.onnx")));
        assert!(rendered.contains(&format!("det: {prefix}/models/det_10g.onnx")));
        assert!(rendered.contains(&format!("lite_rec: {prefix}/models/w600k_mbf.onnx")));
        assert!(rendered.contains("dir: data/captures"), "data/ 仍相对数据根");
        // ensure_default_config_with 安装模式写出绝对模型路径并可被 rw_core 解析
        assert!(ensure_default_config_with(&root, Some(&install), Some(lad.to_str().unwrap())).unwrap());
        let cfg_path = root.join("config.yaml");
        let text = fs::read_to_string(&cfg_path).unwrap();
        assert!(text.contains(&format!("rec: {prefix}/models/w600k_r50.onnx")));
        let cfg = load_config_with_root(&cfg_path, Some(&root)).unwrap();
        let norm = |s: &str| s.replace('\\', "/").to_lowercase();
        assert_eq!(norm(&cfg.vision.models.det), format!("{prefix}/models/det_10g.onnx").to_lowercase());
        let det_model = cfg
            .detector
            .as_ref()
            .and_then(|d| d.get("onnx_model"))
            .and_then(|v| v.as_str())
            .expect("detector.onnx_model");
        assert_eq!(norm(det_model), format!("{prefix}/models/yolov8n.onnx").to_lowercase());
        // 便携模式（无 installed.flag 路径 / 非 LOCALAPPDATA root）保持相对模型路径
        let portable_root = base.join("portable");
        assert!(ensure_default_config_with(&portable_root, Some(&install), Some(lad.to_str().unwrap())).unwrap());
        let ptext = fs::read_to_string(portable_root.join("config.yaml")).unwrap();
        assert!(ptext.contains("det: models/det_10g.onnx"), "portable keeps relative models");
        assert_eq!(ptext, DEFAULT_CONFIG_YAML);
        cleanup(&base);
    }

    #[test]
    fn ui_onboarded_defaults_false_and_roundtrips_true() {
        let root = fixture("onboarded");
        let st = AppState::new(root.clone());
        let s0 = get_settings_impl(&st).unwrap();
        assert!(!s0.ui.onboarded);
        let s1 = save_settings_impl(&st, &SettingsPatch { ui_onboarded: Some(true), ..Default::default() }).unwrap();
        assert!(s1.ui.onboarded);
        let local = fs::read_to_string(root.join("config.local.yaml")).unwrap();
        let doc = serde_yaml::from_str::<Value>(&local).unwrap();
        assert_eq!(doc["ui"]["onboarded"].as_bool(), Some(true));
        assert!(get_settings_impl(&st).unwrap().ui.onboarded);
        cleanup(&root);
    }

    #[test]
    fn ui_onboarded_main_and_local_precedence() {
        let root = temp_root("onbprec");
        fs::write(root.join("config.yaml"), "ui:\n  onboarded: true\n").unwrap();
        let st = AppState::new(root.clone());
        assert!(read_ui_onboarded(&st));
        fs::write(root.join("config.local.yaml"), "ui:\n  onboarded: false\n").unwrap();
        assert!(!read_ui_onboarded(&st));
        fs::remove_file(root.join("config.local.yaml")).unwrap();
        fs::write(root.join("config.yaml"), "camera:\n  index: 0\n").unwrap();
        assert!(!read_ui_onboarded(&st));
        cleanup(&root);
    }

    #[test]
    fn parse_camera_list_output_handles_noise_and_failure() {
        let out = "[dshow @ 0001] noise line\n{\"ok\":true,\"videos\":[\"EMEET SmartCam C60E 4K\",\"Camera (NVIDIA Broadcast)\"],\"audios\":[\"Mic\"]}\n";
        let r = parse_camera_list_output(out).unwrap();
        assert!(r.ok);
        assert_eq!(r.videos.len(), 2);
        assert_eq!(r.videos[1], "Camera (NVIDIA Broadcast)");
        assert_eq!(r.audios, vec!["Mic".to_string()]);
        let f = parse_camera_list_output("log\n{\"ok\":false,\"error\":\"ffmpeg missing\"}\n").unwrap();
        assert!(!f.ok && f.videos.is_empty());
        assert_eq!(f.error.as_deref(), Some("ffmpeg missing"));
        // 最后一行有效 JSON 优先
        let two = "{\"ok\":false,\"error\":\"old\"}\n{\"ok\":true,\"videos\":[\"A\"],\"audios\":[]}\n";
        assert_eq!(parse_camera_list_output(two).unwrap().videos, vec!["A".to_string()]);
        assert!(parse_camera_list_output("no json here").is_err());
        assert!(parse_camera_list_output("").is_err());
        assert_eq!(media_list_args(), vec!["probe", "--list", "--json"]);
    }

    #[test]
    fn list_cameras_missing_tool_returns_readable_error() {
        let root = temp_root("nolisttool");
        let st = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
        let r = list_cameras_impl(&st);
        assert!(!r.ok);
        assert!(r.videos.is_empty());
        assert!(r.error.unwrap().contains("rw-media-cli"));
        cleanup(&root);
    }

    #[test]
    fn probe_camera_args_and_missing_tool_failure() {
        let args = probe_camera_args(1, "D:/root/var/state/probe_camera.jpg", Some("D:/root/config.yaml"));
        assert_eq!(args[0], "probe");
        assert_eq!(
            args.iter().position(|a| a == "--device").map(|i| args[i + 1].as_str()),
            Some("1")
        );
        assert_eq!(
            args.iter().position(|a| a == "--out").map(|i| args[i + 1].as_str()),
            Some("D:/root/var/state/probe_camera.jpg")
        );
        assert!(args.contains(&"--config".to_string()));
        let no_cfg = probe_camera_args(0, "x.jpg", None);
        assert!(!no_cfg.contains(&"--config".to_string()));
        let root = temp_root("nocam");
        let st = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
        let r = probe_camera_impl(&st, 0);
        assert!(!r.ok);
        assert!(r.image_path.is_none());
        assert!(r.error.unwrap().contains("rw-media-cli"));
        let too_big = probe_camera_impl(&st, 65);
        assert!(!too_big.ok);
        assert!(too_big.error.unwrap().contains("0–64"));
        cleanup(&root);
    }

    #[test]
    fn probe_camera_selection_args_rules() {
        let dev_args = probe_camera_selection_args(Some(2), Some("rtsp://u:p@h/s"), "o.jpg", Some("c.yaml")).unwrap();
        assert_eq!(dev_args[0], "probe");
        assert_eq!(dev_args.iter().position(|a| a == "--device").map(|i| dev_args[i + 1].as_str()), Some("2"));
        assert!(!dev_args.contains(&"--source".to_string()), "显式 device 时不带 --source");
        assert!(dev_args.windows(2).any(|w| w == ["--out", "o.jpg"]));
        assert!(dev_args.windows(2).any(|w| w == ["--config", "c.yaml"]));

        let draft = "D:/视频/a b.mp4";
        let src_args = probe_camera_selection_args(None, Some(&format!("  {draft}  ")), "o.jpg", Some("c.yaml")).unwrap();
        assert_eq!(src_args.iter().position(|a| a == "--source").map(|i| src_args[i + 1].as_str()), Some(draft));
        assert!(!src_args.contains(&"--device".to_string()), "--source 草稿绝不带 --device");
        assert!(src_args.windows(2).any(|w| w == ["--out", "o.jpg"]));

        let none_args = probe_camera_selection_args(None, None, "o.jpg", None).unwrap();
        assert!(!none_args.contains(&"--device".to_string()));
        assert!(!none_args.contains(&"--source".to_string()));
        assert!(none_args.windows(2).any(|w| w == ["--out", "o.jpg"]));
        let blank_args = probe_camera_selection_args(None, Some("   "), "o.jpg", None).unwrap();
        assert!(!blank_args.contains(&"--device".to_string()) && !blank_args.contains(&"--source".to_string()));

        assert!(probe_camera_selection_args(Some(65), None, "o.jpg", None).is_err());
        assert!(probe_camera_selection_args(None, Some("rtsp://h/a\0b"), "o.jpg", None).is_err());
        assert!(probe_camera_selection_args(None, Some(&"a".repeat(2049)), "o.jpg", None).is_err());

        let root = temp_root("probe-sel");
        let st = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
        let big = probe_camera_selection_impl(&st, Some(65), None);
        assert!(!big.ok && big.error.unwrap().contains("0–64"));
        let miss = probe_camera_selection_impl(&st, None, Some("rtsp://user:secretpw@127.0.0.1:1/x"));
        assert!(!miss.ok);
        assert!(miss.error.unwrap().contains("rw-media-cli"));
        cleanup(&root);
    }

    #[test]
    fn enroll_owner_args_parse_and_validation() {
        let args = enroll_owner_args(
            "本人",
            "D:/root/var/state/probe_camera.jpg",
            "D:/root/data/identity/templates.json",
            "D:/root/config.yaml",
            Some("D:/app/models"),
        );
        assert_eq!(args[0], "enroll");
        let val = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].clone());
        assert_eq!(val("--name").as_deref(), Some("本人"));
        assert_eq!(val("--img").as_deref(), Some("D:/root/var/state/probe_camera.jpg"));
        assert_eq!(val("--kind").as_deref(), Some("owner"));
        assert_eq!(val("--store").as_deref(), Some("D:/root/data/identity/templates.json"));
        assert_eq!(val("--config").as_deref(), Some("D:/root/config.yaml"));
        assert_eq!(val("--models-dir").as_deref(), Some("D:/app/models"));
        let no_md = enroll_owner_args("n", "i.jpg", "s.json", "c.yaml", None);
        assert!(!no_md.contains(&"--models-dir".to_string()));
        assert_eq!(
            parse_enroll_templates("loading...\nenroll status=ok name=本人 kind=owner templates=4 store=D:/x/templates.json\n"),
            Some(4)
        );
        assert_eq!(parse_enroll_templates("enroll status=ok name=a kind=owner templates=2"), Some(2));
        assert_eq!(parse_enroll_templates("garbage templates=9"), None);
        let root = temp_root("enrollval");
        let st = AppState::new(root.clone());
        let jpg = root.join("me.JPG");
        fs::write(&jpg, b"jpg").unwrap();
        let png = root.join("me.png");
        fs::write(&png, b"png").unwrap();
        let bad = root.join("me.gif");
        fs::write(&bad, b"gif").unwrap();
        assert!(validate_enroll_image_path(&st, jpg.to_str().unwrap()).is_ok());
        assert!(validate_enroll_image_path(&st, png.to_str().unwrap()).is_ok());
        assert!(validate_enroll_image_path(&st, bad.to_str().unwrap()).is_err());
        assert!(validate_enroll_image_path(&st, root.join("missing.jpg").to_str().unwrap()).is_err());
        assert!(validate_enroll_image_path(&st, "  ").is_err());
        let st2 = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
        let r1 = enroll_owner_impl(&st2, "  ", Some(jpg.to_str().unwrap()), false, None);
        assert!(!r1.ok);
        assert!(r1.error.unwrap().contains("称呼"));
        let r2 = enroll_owner_impl(&st2, "本人", Some(jpg.to_str().unwrap()), false, None);
        assert!(!r2.ok);
        assert!(r2.error.unwrap().contains("rw-vision-cli"));
        assert_eq!(r2.templates_added, 0);
        cleanup(&root);
    }

    #[test]
    fn safe_state_media_allows_only_probe_and_enroll_shots() {
        let root = PathBuf::from("D:/proj");
        let st = AppState::new(root);
        assert!(st.safe_state_media("D:/proj/var/state/probe_camera.jpg").is_some());
        assert!(st.safe_state_media("var/state/probe_1.jpg").is_some());
        assert!(st.safe_state_media("D:/proj/var/state/enroll_shot.jpg").is_some());
        assert!(st.safe_state_media("D:/proj/var/state/other.jpg").is_none());
        assert!(st.safe_state_media("D:/proj/var/state/probe_camera.png").is_none());
        assert!(st.safe_state_media("D:/proj/var/state/../captures/x/probe_a.jpg").is_none());
        assert!(st.safe_state_media("D:/proj/var/state/probe_x.jpg/../../secret.jpg").is_none());
        assert!(st.safe_state_media("D:/proj/var/state/enroll_shot2.jpg").is_none());
        assert!(st.safe_state_media("D:/proj/data/captures/2026-12-26/probe_a.jpg").is_none());
        assert!(st.safe_state_media("").is_none());
        assert!(probe_camera_out_path(Path::new("D:/proj")).ends_with(Path::new("var/state/probe_camera.jpg")));
        assert!(enroll_shot_out_path(Path::new("D:/proj")).ends_with(Path::new("var/state/enroll_shot.jpg")));
    }

    // ---- F7-B2: 多渠道通知 / 期望状态 / 心跳摘要 / 自启 + 看门狗 / 单实例 ----

    #[test]
    fn mask_secret_hides_full_value() {
        assert_eq!(mask_secret(""), "");
        assert_eq!(mask_secret("   "), "");
        let raw = "AT_abcdef1234567890SECRET";
        let m = mask_secret(raw);
        assert!(!m.contains("SECRET"), "{m}");
        assert!(!m.contains("abcdef"), "{m}");
        assert!(m.starts_with("***"), "{m}");
        let short = mask_secret("ab");
        assert!(!short.contains("ab"), "{short}");
    }

    #[test]
    fn get_settings_exposes_all_notify_channels_and_masks_secrets() {
        let root = temp_root("notify4ch");
        fs::write(
            root.join("config.yaml"),
            "notify:\n  channel: webhook\n  channels: [webhook, wxpusher, serverchan]\n  wecom_bot:\n    webhook: 'https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=WECOMKEY999'\n    events: true\n  webhook:\n    url: 'https://hook.example.com/a/b?token=WHTOKEN888'\n    events: false\n    digest: false\n  wxpusher:\n    app_token: 'AT_wxpusher_SECRET_777'\n    uid: '  UID_ABC123  '\n    events: true\n    digest: false\n  serverchan:\n    sendkey: 'SCT_serverchan_SECRET_666'\n    events: false\n    digest: true\n",
        )
        .unwrap();
        let st = AppState::new(root.clone());
        let s = get_settings_impl(&st).unwrap();
        assert_eq!(s.notify.channels, vec!["webhook", "wxpusher", "serverchan"]);
        assert!(s.notify.webhook.url_set);
        assert!(!s.notify.webhook.url_masked.contains("WHTOKEN888"));
        assert!(!s.notify.webhook.events);
        assert!(!s.notify.webhook.digest);
        assert!(s.notify.wxpusher.app_token_set);
        assert!(!s.notify.wxpusher.app_token_masked.contains("SECRET"), "{}", s.notify.wxpusher.app_token_masked);
        assert!(!s.notify.wxpusher.app_token_masked.contains("AT_wxpusher"));
        assert_eq!(s.notify.wxpusher.uid, "UID_ABC123");
        assert!(s.notify.wxpusher.events);
        assert!(!s.notify.wxpusher.digest);
        assert!(s.notify.serverchan.sendkey_set);
        assert!(!s.notify.serverchan.sendkey_masked.contains("SECRET"), "{}", s.notify.serverchan.sendkey_masked);
        assert!(!s.notify.serverchan.events);
        assert!(s.notify.serverchan.digest);
        // 明文不得出现在序列化后的设置 JSON 里
        let json = serde_json::to_string(&s).unwrap();
        for secret in ["WECOMKEY999", "WHTOKEN888", "AT_wxpusher_SECRET_777", "SCT_serverchan_SECRET_666"] {
            assert!(!json.contains(secret), "secret leaked: {secret}");
        }
        cleanup(&root);
    }

    #[test]
    fn save_settings_channels_array_and_channel_fields() {
        let root = fixture("notify-save");
        let st = AppState::new(root.clone());
        let patch = SettingsPatch {
            notify_channels: Some(vec!["webhook".into(), "WxPusher".into(), "webhook".into(), " serverchan ".into()]),
            notify_webhook_url: Some("https://hook.example.com/a/b?token=NEWWHTOKEN".into()),
            notify_webhook_events: Some(false),
            notify_webhook_digest: Some(false),
            notify_wxpusher_app_token: Some("  AT_new_token_123456  ".into()),
            notify_wxpusher_uid: Some("  UID_XYZ  ".into()),
            notify_wxpusher_events: Some(false),
            notify_wxpusher_digest: Some(false),
            notify_serverchan_sendkey: Some("SCT_new_sendkey_98765".into()),
            notify_serverchan_events: Some(false),
            notify_serverchan_digest: Some(false),
            ..Default::default()
        };
        let saved = save_settings_impl(&st, &patch).unwrap();
        assert_eq!(saved.notify.channels, vec!["webhook", "wxpusher", "serverchan"], "去重保序");
        assert_eq!(saved.notify.channel, "webhook", "旧 channel 字段取 first 向后兼容");
        assert!(saved.notify.webhook.url_set);
        assert!(!saved.notify.webhook.events && !saved.notify.webhook.digest);
        assert!(saved.notify.wxpusher.app_token_set);
        assert_eq!(saved.notify.wxpusher.uid, "UID_XYZ");
        assert!(!saved.notify.wxpusher.events && !saved.notify.wxpusher.digest);
        assert!(saved.notify.serverchan.sendkey_set);
        assert!(!saved.notify.serverchan.events && !saved.notify.serverchan.digest);
        let doc = serde_yaml::from_str::<Value>(&fs::read_to_string(root.join("config.local.yaml")).unwrap()).unwrap();
        let chs: Vec<&str> = doc["notify"]["channels"].as_sequence().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(chs, vec!["webhook", "wxpusher", "serverchan"]);
        assert_eq!(doc["notify"]["channel"].as_str(), Some("webhook"));
        assert_eq!(doc["notify"]["webhook"]["url"].as_str(), Some("https://hook.example.com/a/b?token=NEWWHTOKEN"));
        assert_eq!(doc["notify"]["wxpusher"]["uid"].as_str(), Some("UID_XYZ"));
        assert_eq!(doc["notify"]["wxpusher"]["app_token"].as_str(), Some("AT_new_token_123456"));
        assert_eq!(doc["notify"]["serverchan"]["sendkey"].as_str(), Some("SCT_new_sendkey_98765"));
        assert_eq!(doc["notify"]["wxpusher"]["digest"].as_bool(), Some(false));
        // 掩码占位值不得覆盖已有凭据
        let _ = save_settings_impl(
            &st,
            &SettingsPatch {
                notify_wxpusher_app_token: Some("***".into()),
                notify_serverchan_sendkey: Some(" SCT_con*** ".into()),
                notify_webhook_url: Some("".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let local = fs::read_to_string(root.join("config.local.yaml")).unwrap();
        assert!(local.contains("AT_new_token_123456"), "{local}");
        assert!(local.contains("SCT_new_sendkey_98765"), "{local}");
        assert!(local.contains("NEWWHTOKEN"), "{local}");
        cleanup(&root);
    }

    #[test]
    fn save_settings_empty_channels_disables_and_legacy_channel_clears_channels() {
        let root = fixture("notify-empty");
        let st = AppState::new(root.clone());
        let saved = save_settings_impl(&st, &SettingsPatch { notify_channels: Some(vec![]), ..Default::default() }).unwrap();
        assert!(saved.notify.channels.is_empty(), "空数组 = 全禁");
        assert_eq!(saved.notify.channel, "none");
        let doc = serde_yaml::from_str::<Value>(&fs::read_to_string(root.join("config.local.yaml")).unwrap()).unwrap();
        assert_eq!(doc["notify"]["channels"].as_sequence().map(|s| s.len()), Some(0));
        assert_eq!(doc["notify"]["channel"].as_str(), Some("none"));
        // 旧字段 notify_channel：写 channel 并清 channels，使 effective_channels 回退
        let saved2 = save_settings_impl(&st, &SettingsPatch { notify_channel: Some("serverchan".into()), ..Default::default() }).unwrap();
        assert_eq!(saved2.notify.channel, "serverchan");
        assert_eq!(saved2.notify.channels, vec!["serverchan"]);
        let doc2 = serde_yaml::from_str::<Value>(&fs::read_to_string(root.join("config.local.yaml")).unwrap()).unwrap();
        assert!(doc2["notify"]["channels"].is_null(), "channels 应被清为 null：{:?}", doc2["notify"]["channels"]);
        let cfg = load_config_with_root(&root.join("config.yaml"), Some(&root)).unwrap();
        assert_eq!(rw_core::config::effective_channels(&cfg.notify), vec!["serverchan"]);
        cleanup(&root);
    }

    #[test]
    fn save_settings_rejects_invalid_notify_channels() {
        let root = fixture("notify-bad");
        let st = AppState::new(root.clone());
        for bad in [vec!["sms".to_string()], vec!["wecom_bot".to_string(), "bogus".to_string()], vec!["none".to_string()]] {
            let p = SettingsPatch { notify_channels: Some(bad.clone()), ..Default::default() };
            assert!(save_settings_impl(&st, &p).is_err(), "should reject {bad:?}");
        }
        assert!(!root.join("config.local.yaml").exists());
        // 非法凭据格式
        let p = SettingsPatch { notify_wxpusher_app_token: Some("bad token".into()), ..Default::default() };
        assert!(save_settings_impl(&st, &p).is_err());
        let p = SettingsPatch { notify_serverchan_sendkey: Some("bad\nkey".into()), ..Default::default() };
        assert!(save_settings_impl(&st, &p).is_err());
        let p = SettingsPatch { notify_webhook_url: Some("ftp://nope".into()), ..Default::default() };
        assert!(save_settings_impl(&st, &p).is_err());
        assert!(!root.join("config.local.yaml").exists());
        cleanup(&root);
    }

    #[test]
    fn test_notify_channel_whitelist_covers_all_channels() {
        let root = temp_root("notifytest");
        let st = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
        for ch in ["wecom_bot", "webhook", "wxpusher", "serverchan"] {
            let r = test_notify_impl(&st, ch, false);
            assert_eq!(r.channel, ch);
            assert!(r.error.unwrap_or_default().contains("rw-core-cli"), "{ch} 应通过白名单校验");
        }
        for ch in ["none", "log", "sms"] {
            let bad = test_notify_impl(&st, ch, true);
            assert!(!bad.ok && !bad.sent, "{ch} 不应假报发送成功: {bad:?}");
            let e = bad.error.unwrap_or_default();
            assert!(e.contains("渠道"), "{ch}: {e}");
        }
        cleanup(&root);
    }

    #[test]
    fn settings_digest_defaults_false_when_yaml_omits_digest() {
        let root = temp_root("digest_def");
        fs::write(root.join("config.yaml"), "notify:\n  channel: wecom_bot\n").unwrap();
        let st = AppState::new(root.clone());
        let s = get_settings_impl(&st).unwrap();
        assert!(!s.notify.webhook.digest && !s.notify.wxpusher.digest && !s.notify.serverchan.digest);
        cleanup(&root);
    }

    #[test]
    fn status_desired_running_reads_desired_state_file() {
        let root = temp_root("desired");
        assert!(!read_desired_running(&root), "缺失 → false");
        fs::create_dir_all(root.join("var/state")).unwrap();
        fs::write(root.join("var/state/desired_state.json"), r#"{"desired":true,"updated_ms":1700000000000}"#).unwrap();
        assert!(read_desired_running(&root));
        fs::write(root.join("var/state/desired_state.json"), "{not json").unwrap();
        assert!(!read_desired_running(&root), "损坏 → false");
        let p = StatusPayload::from(AgentStatus::default());
        assert!(!p.desired_running);
        let payload = serde_json::to_string(&p).unwrap();
        assert!(payload.contains("\"desired_running\":false"), "{payload}");
        cleanup(&root);
    }

    #[test]
    fn heartbeat_settings_include_local_activity_and_last_ping() {
        let root = fixture("hb");
        let st = AppState::new(root.clone());
        let s = get_settings_impl(&st).unwrap();
        assert!(s.heartbeat.local_active);
        assert_eq!(s.heartbeat.last_ping_ok, None);
        assert_eq!(s.heartbeat.last_ping_at, None);
        assert_eq!(s.heartbeat.last_ping_error, None);
        fs::create_dir_all(root.join("var/state")).unwrap();
        fs::write(
            root.join("var/state/heartbeat_last.json"),
            r#"{"ok":true,"at_ms":1700000000000,"status":200,"elapsed_ms":120,"error":null}"#,
        )
        .unwrap();
        let s2 = get_settings_impl(&st).unwrap();
        assert_eq!(s2.heartbeat.last_ping_ok, Some(true));
        assert_eq!(s2.heartbeat.last_ping_at.as_deref(), Some("2023-11-14T22:13:20Z"));
        assert_eq!(s2.heartbeat.last_ping_error, None);
        assert!(s2.heartbeat.local_active);
        fs::write(
            root.join("var/state/heartbeat_last.json"),
            r#"{"ok":false,"at_ms":1700000060000,"status":null,"elapsed_ms":10000,"error":"timeout"}"#,
        )
        .unwrap();
        let s3 = get_settings_impl(&st).unwrap();
        assert_eq!(s3.heartbeat.last_ping_ok, Some(false));
        assert_eq!(s3.heartbeat.last_ping_error.as_deref(), Some("timeout"));
        assert_eq!(s3.heartbeat.last_ping_at.as_deref(), Some("2023-11-14T22:14:20Z"));
        // 损坏文件不报错
        fs::write(root.join("var/state/heartbeat_last.json"), "oops").unwrap();
        let s4 = get_settings_impl(&st).unwrap();
        assert_eq!(s4.heartbeat.last_ping_ok, None);
        cleanup(&root);
    }

    #[test]
    fn format_utc_ms_renders_iso_utc() {
        assert_eq!(format_utc_ms(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc_ms(1700000000000), "2023-11-14T22:13:20Z");
        assert_eq!(format_utc_ms(1_700_000_000_999), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn autostart_command_quotes_paths_and_uses_if_desired() {
        let cmd = build_autostart_command(
            Path::new("C:/Program Files/room-watch"),
            Path::new("C:/Users/Alice/App Data/room-watch"),
            Path::new("C:/Users/Alice/App Data/room-watch/config.yaml"),
        );
        assert_eq!(
            cmd,
            "\"C:\\Program Files\\room-watch\\rw-agent-cli.exe\" start --if-desired --root \"C:\\Users\\Alice\\App Data\\room-watch\" --config \"C:\\Users\\Alice\\App Data\\room-watch\\config.yaml\""
        );
        let args = autostart_args(Some(true), Some(&cmd));
        assert_eq!(args[0], "autostart");
        assert!(args.contains(&"--enable".to_string()));
        let i = args.iter().position(|a| a == "--command").expect("--command");
        assert_eq!(args[i + 1], cmd);
        assert_eq!(args.last().map(|s| s.as_str()), Some("--json"));
        let dis = autostart_args(Some(false), None);
        assert_eq!(dis, vec!["autostart", "--disable", "--json"]);
        let stt = autostart_args(None, None);
        assert_eq!(stt, vec!["autostart", "--status", "--json"]);
    }

    #[test]
    fn parse_autostart_json_passes_watchdog_fields() {
        let r = parse_autostart_json(
            r#"{"ok":true,"enabled":true,"key":"HKCU\\Run","value_name":"room-watch","command":"x","watchdog_enabled":true,"watchdog_task":"room-watch-watchdog","watchdog_error":null}"#,
        )
        .unwrap();
        assert!(r.ok && r.enabled);
        assert_eq!(r.watchdog_enabled, Some(true));
        assert_eq!(r.watchdog_task.as_deref(), Some("room-watch-watchdog"));
        assert_eq!(r.watchdog_error, None);
        let r2 = parse_autostart_json(
            r#"{"ok":true,"enabled":true,"watchdog_enabled":false,"watchdog_task":"room-watch-watchdog","watchdog_error":"schtasks denied"}"#,
        )
        .unwrap();
        assert_eq!(r2.watchdog_enabled, Some(false));
        assert_eq!(r2.watchdog_error.as_deref(), Some("schtasks denied"));
        let r3 = parse_autostart_json(r#"{"ok":true,"enabled":false}"#).unwrap();
        assert_eq!(r3.watchdog_enabled, None);
        // 失败时也不丢看门狗字段
        let r4 = parse_autostart_json(
            r#"{"ok":true,"action":"enable","enabled":true,"watchdog_enabled":false,"watchdog_error":"task create failed"}"#,
        )
        .unwrap();
        assert!(!r4.ok, "看门狗安装失败不得再报 ok=true: {r4:?}");
        assert!(r4.enabled, "Run 已写入时 enabled 应如实为 true");
        assert!(r4.message.contains("看门狗"), "message 应说明看门狗失败: {}", r4.message);
        assert_eq!(r4.watchdog_error.as_deref(), Some("task create failed"));
        assert!(r4.error.as_deref().unwrap_or("").contains("task create failed"), "error 字段带原因: {:?}", r4.error);
        // 模拟 rw-aux-cli 非零退出码但 stdout 携带部分失败 JSON
        let partial_json = r#"{"ok":false,"action":"enable","enabled":true,"message":"启动项已开启，但看门狗任务未生效","error":"schtasks create failed","watchdog_enabled":false,"watchdog_error":"schtasks create failed"}"#;
        let pr = autostart_output_to_result(false, 1, partial_json, "");
        assert!(!pr.ok && pr.enabled, "code=1 但 Run 已开启应保留 enabled=true: {pr:?}");
        assert!(pr.message.contains("看门狗") && pr.error.as_deref().unwrap_or("").contains("schtasks create failed"), "{pr:?}");
        let non_json = autostart_output_to_result(false, 2, "not-json", "boom stderr");
        assert!(!non_json.ok && non_json.error.is_some());
        assert!(autostart_status_extra_args(true).iter().any(|a| a == "--registry-only"));
        assert!(autostart_status_extra_args(false).is_empty());
        assert!(autostart_fully_ok(&parse_autostart_json(r#"{"ok":true,"enabled":true,"action":"enable","watchdog_enabled":true}"#).unwrap()));
        assert!(!autostart_fully_ok(&parse_autostart_json(r#"{"ok":true,"action":"enable","enabled":true,"watchdog_enabled":false,"watchdog_error":"x"}"#).unwrap()));
    }

    #[test]
    fn write_local_yaml_leaf_preserves_other_keys_and_ensure_default_autostart() {
        let root = fixture("autostart-init");
        let st = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
        fs::write(root.join("config.local.yaml"), "# keep\ncamera:\n  width: 1280\nui:\n  onboarded: true\n").unwrap();
        write_local_yaml_leaf(&st, &["ui", "autostart_initialized"], Value::Bool(true)).unwrap();
        let doc = serde_yaml::from_str::<Value>(&fs::read_to_string(root.join("config.local.yaml")).unwrap()).unwrap();
        assert_eq!(doc["ui"]["autostart_initialized"].as_bool(), Some(true));
        assert_eq!(doc["ui"]["onboarded"].as_bool(), Some(true));
        assert_eq!(doc["camera"]["width"].as_i64(), Some(1280));
        assert!(read_ui_autostart_initialized(&st));

        // 工具缺失 → 初始化未完整成功，不写 initialized/tray_v 标记以便下次重试
        let root2 = fixture("autostart-first");
        let st2 = AppState::new(root2.clone()).with_tool_dir(root2.join("no-tools"));
        assert!(!read_ui_autostart_initialized(&st2));
        let before = fs::read_to_string(root2.join("config.yaml")).unwrap();
        let local_before = fs::read_to_string(root2.join("config.local.yaml")).ok();
        ensure_default_autostart_inner(&st2, false);
        assert!(!read_ui_autostart_initialized(&st2), "默认自启未完整成功不得锁死 initialized 标记");
        assert_eq!(fs::read_to_string(root2.join("config.local.yaml")).ok(), local_before);
        assert_eq!(fs::read_to_string(root2.join("config.yaml")).unwrap(), before, "主配置不动");
        // selftest 跳过
        let root3 = fixture("autostart-selftest");
        let st3 = AppState::new(root3.clone()).with_tool_dir(root3.join("no-tools"));
        ensure_default_autostart_inner(&st3, true);
        assert!(!root3.join("config.local.yaml").exists(), "selftest 不写配置");
        // set_autostart 失败不写 initialized 标记
        let r = set_autostart_impl(&st3, true);
        assert!(!r.ok);
        assert!(!read_ui_autostart_initialized(&st3));
        cleanup(&root);
        cleanup(&root2);
        cleanup(&root3);
    }

    fn apply_marker_updates_for_test(st: &AppState, enable: bool, r: &AutostartResult) {
        apply_autostart_marker_plan(st, enable, r);
        // 与生产一致（apply_autostart_marker_plan 内部走同一 write_local_yaml_leaf 路径）；
        // 额外断言写入本身成功由下方读回校验承担。
    }

    fn startup_will_auto_enable_for_test(st: &AppState) -> bool {
        let initialized = read_ui_autostart_initialized(st);
        let needs_migration = needs_tray_autostart_migration(&read_local_yaml_doc(st));
        should_auto_enable_on_startup(initialized, needs_migration)
    }

    #[test]
    fn autostart_marker_updates_decision_table() {
        let full_en = AutostartResult { ok: true, enabled: true, error: None, watchdog_error: None, watchdog_enabled: Some(true), ..Default::default() };
        assert_eq!(
            autostart_marker_updates(true, &full_en),
            vec![("autostart_initialized", Value::Bool(true)), ("autostart_tray_v", Value::from(1))]
        );
        // 带 error 字段即使有 ok 也不视为完整成功
        let mut err_en = full_en.clone();
        err_en.error = Some("warn".into());
        assert_eq!(autostart_marker_updates(true, &err_en).len(), 2, "partial enable 写 initialized + tray_v=0");

        // enable 部分失败：Run 已开但看门狗失败 → initialized=true，不写 tray_v
        let part_en = AutostartResult {
            ok: false, enabled: true, error: Some("wd failed".into()), watchdog_error: Some("wd failed".into()),
            watchdog_enabled: Some(false), ..Default::default()
        };
        let pu = autostart_marker_updates(true, &part_en);
        assert_eq!(pu, vec![("autostart_initialized", Value::Bool(true)), ("autostart_tray_v", Value::from(0))]);

        // enable Run 未开 → 不写新标记
        let fail_en = AutostartResult { ok: false, enabled: false, error: Some("run failed".into()), ..Default::default() };
        assert!(autostart_marker_updates(true, &fail_en).is_empty());

        // disable 且 Run 实际已关闭 → 无论看门狗删成与否都写 initialized=true + tray_v=1
        let dis_ok = AutostartResult { ok: true, enabled: false, ..Default::default() };
        let dis_wd_fail = AutostartResult {
            ok: false, enabled: false, error: Some("watchdog delete failed".into()),
            watchdog_error: Some("watchdog delete failed".into()), watchdog_enabled: Some(true), ..Default::default()
        };
        for r in [&dis_ok, &dis_wd_fail] {
            assert_eq!(
                autostart_marker_updates(false, r),
                vec![("autostart_initialized", Value::Bool(true)), ("autostart_tray_v", Value::from(1))]
            );
        }

        // disable 但 Run 仍开启 → 不写新标记
        let dis_still_on = AutostartResult { ok: false, enabled: true, error: Some("reg denied".into()), ..Default::default() };
        assert!(autostart_marker_updates(false, &dis_still_on).is_empty());
    }

    #[test]
    fn manual_disable_never_auto_enables_on_restart_and_partial_enable_retries_via_migration() {
        // 场景 A：原本已有 initialized=true 且缺 tray_v（或旧配置），手动 disable Run 已关闭（看门狗删失败也算）
        for dog_failed in [false, true] {
            let root = fixture(&format!("manual-dis-a-{dog_failed}"));
            let st = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
            write_local_yaml_leaf(&st, &["ui", "autostart_initialized"], Value::Bool(true)).unwrap();
            write_local_yaml_leaf(&st, &["ui", "onboarded"], Value::Bool(true)).unwrap();
            let r = if dog_failed {
                AutostartResult {
                    ok: false, enabled: false, error: Some("watchdog delete failed".into()),
                    watchdog_error: Some("watchdog delete failed".into()), ..Default::default()
                }
            } else {
                AutostartResult { ok: true, enabled: false, ..Default::default() }
            };
            apply_marker_updates_for_test(&st, false, &r);
            let initialized = read_ui_autostart_initialized(&st);
            let migration = needs_tray_autostart_migration(&read_local_yaml_doc(&st));
            assert!(initialized && !migration, "dog_failed={dog_failed}: 手动关闭后不应再标成待迁移: initialized={initialized} migration={migration}");
            assert!(!startup_will_auto_enable_for_test(&st), "dog_failed={dog_failed}: 手动关闭重启后绝不能自动开启");
            // 同时验证 onboarded 等其它键保留
            let doc = read_local_yaml_doc(&st);
            assert_eq!(doc["ui"]["onboarded"].as_bool(), Some(true));
            cleanup(&root);
        }

        // 场景 B：原本没有任何 ui.autostart 标记（首次未初始化），手动 disable Run 已关闭（含狗删除失败）→ 重启不强开
        for dog_failed in [false, true] {
            let root = fixture(&format!("manual-dis-b-{dog_failed}"));
            let st = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
            assert!(!read_ui_autostart_initialized(&st));
            let r = AutostartResult {
                ok: !dog_failed, enabled: false,
                error: if dog_failed { Some("watchdog delete failed".into()) } else { None },
                watchdog_error: if dog_failed { Some("watchdog delete failed".into()) } else { None },
                ..Default::default()
            };
            apply_marker_updates_for_test(&st, false, &r);
            assert!(read_ui_autostart_initialized(&st), "dog_failed={dog_failed}");
            assert!(!needs_tray_autostart_migration(&read_local_yaml_doc(&st)));
            assert!(!startup_will_auto_enable_for_test(&st), "dog_failed={dog_failed}: 空标记配置手动关闭后重启被强开");
            cleanup(&root);
        }

        // enable 部分失败（Run 已开狗未装）：写 initialized=true、不写 tray_v → 下次启动走迁移分支重试补装狗
        let root = fixture("partial-en-retry");
        let st = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
        let part_en = AutostartResult {
            ok: false, enabled: true, error: Some("wd".into()), watchdog_error: Some("wd".into()),
            watchdog_enabled: Some(false), ..Default::default()
        };
        apply_marker_updates_for_test(&st, true, &part_en);
        let initialized = read_ui_autostart_initialized(&st);
        let migration = needs_tray_autostart_migration(&read_local_yaml_doc(&st));
        assert!(initialized && migration, "partial enable 应进入迁移重试分支");
        assert!(should_auto_enable_on_startup(initialized, migration), "迁移分支负责幂等重试补装狗");
        cleanup(&root);

        // disable 但 Run 仍开启：保留配置原有标记不被改写
        let root = fixture("disable-run-still-on");
        let st = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
        write_local_yaml_leaf(&st, &["ui", "autostart_initialized"], Value::Bool(true)).unwrap();
        write_local_yaml_leaf(&st, &["ui", "autostart_tray_v"], Value::from(1)).unwrap();
        let still_on = AutostartResult { ok: false, enabled: true, error: Some("denied".into()), ..Default::default() };
        apply_marker_updates_for_test(&st, false, &still_on);
        assert!(read_ui_autostart_initialized(&st));
        assert!(!needs_tray_autostart_migration(&read_local_yaml_doc(&st)), "原 tray_v=1 保持不变");
        cleanup(&root);
    }

    #[test]
    fn partial_enable_marker_plan_clears_stale_tray_v_via_production_apply_path() {
        let root = fixture("stale-tray-v-reset");
        let st = AppState::new(root.clone()).with_tool_dir(root.join("no-tools"));
        // 预置旧标记：initialized=true 且 tray_v=1（如手动关闭后重新开启但狗装失败）
        fs::write(
            root.join("config.local.yaml"),
            "# keep\nui:\n  autostart_initialized: true\n  autostart_tray_v: 1\n",
        )
        .unwrap();

        let part_err = AutostartResult {
            ok: false,
            enabled: true,
            error: Some("watchdog install failed".into()),
            watchdog_error: Some("watchdog install failed".into()),
            watchdog_enabled: Some(false),
            ..Default::default()
        };
        // 直接调用生产 set_autostart_impl 使用的同一应用函数
        apply_autostart_marker_plan(&st, true, &part_err);
        let doc1 = read_local_yaml_doc(&st);
        let tray_v1 = doc1["ui"]["autostart_tray_v"].clone();
        assert_eq!(tray_v1.as_i64(), Some(0), "旧 tray_v=1 必须被覆盖为整数 0: {tray_v1:?}");
        assert!(tray_v1.as_bool().is_none(), "tray_v 必须写整数而非 bool: {tray_v1:?}");
        assert_eq!(doc1["ui"]["autostart_initialized"].as_bool(), Some(true));
        let mig1 = needs_tray_autostart_migration(&doc1);
        assert!(mig1, "tray_v=0 应触发 needs_tray_autostart_migration=true");
        assert!(
            should_auto_enable_on_startup(read_ui_autostart_initialized(&st), mig1),
            "重启应进入迁移/补装狗分支"
        );

        // 模拟下一次重试完整成功 → tray_v 恢复 1，不再重复迁移
        let full_ok = AutostartResult {
            ok: true,
            enabled: true,
            error: None,
            watchdog_error: None,
            watchdog_enabled: Some(true),
            ..Default::default()
        };
        apply_autostart_marker_plan(&st, true, &full_ok);
        let doc2 = read_local_yaml_doc(&st);
        assert_eq!(doc2["ui"]["autostart_tray_v"].as_i64(), Some(1), "重试成功应恢复 tray_v=1");
        assert!(!needs_tray_autostart_migration(&doc2));
        assert!(!should_auto_enable_on_startup(read_ui_autostart_initialized(&st), needs_tray_autostart_migration(&doc2)));
        assert_eq!(doc2["ui"]["autostart_initialized"].as_bool(), Some(true));
        cleanup(&root);
    }

    #[test]
    fn single_instance_mutex_name_is_stable_and_root_specific() {
        let a = single_instance_mutex_name(Path::new("C:/Users/Alice/room-watch"));
        let b = single_instance_mutex_name(Path::new("c:\\users\\alice\\room-watch\\"));
        assert_eq!(a, b, "大小写 / 斜杠归一");
        assert!(a.starts_with("Local\\room-watch-app-"), "{a}");
        let c = single_instance_mutex_name(Path::new("C:/Users/Bob/room-watch"));
        assert_ne!(a, c);
        assert!(a.len() <= 120, "{a}");
    }

    #[test]
    fn tray_autostart_command_uses_tray_root_and_quotes_spaces() {
        let cmd = build_tray_autostart_command(
            Path::new("D:/Program Files/room-watch"),
            Path::new("C:/Users/Alec/Room Data"),
            Path::new("C:/Users/Alec/Room Data/config.yaml"),
        );
        assert_eq!(
            cmd,
            r#""D:\Program Files\room-watch\rw-app.exe" --tray --root "C:\Users\Alec\Room Data""#
        );
        assert!(!cmd.contains("--config"), "rw-app 不解析 --config，不能写无效参数：{cmd}");
    }

    #[test]
    fn autostart_args_with_watchdog_split_and_fallback() {
        assert_eq!(
            autostart_args_with_watchdog(Some(true), Some("run x"), Some("wd y")),
            vec!["autostart", "--enable", "--command", "run x", "--watchdog-command", "wd y", "--json"]
        );
        // watchdog 缺省或空 → 不附加 --watchdog-command（由 CLI 回退）
        assert_eq!(
            autostart_args_with_watchdog(Some(true), Some("run x"), None),
            vec!["autostart", "--enable", "--command", "run x", "--json"]
        );
        assert_eq!(
            autostart_args_with_watchdog(Some(true), Some("run x"), Some("   ")),
            vec!["autostart", "--enable", "--command", "run x", "--json"]
        );
        // disable / status 不带 watchdog
        assert_eq!(
            autostart_args_with_watchdog(Some(false), None, Some("wd y")),
            vec!["autostart", "--disable", "--json"]
        );
        assert_eq!(
            autostart_args_with_watchdog(None, None, Some("wd y")),
            vec!["autostart", "--status", "--json"]
        );
        // 原 autostart_args 行为完全不变
        assert_eq!(
            autostart_args(Some(true), Some("cmd x")),
            vec!["autostart", "--enable", "--command", "cmd x", "--json"]
        );
    }

    #[test]
    fn tray_autostart_migration_pure_predicate() {
        let y = |s: &str| serde_yaml::from_str::<Value>(s).unwrap();
        assert!(needs_tray_autostart_migration(&y("ui:\n  autostart_initialized: true\n")));
        assert!(needs_tray_autostart_migration(&y("ui:\n  autostart_initialized: true\n  autostart_tray_v: 0\n")));
        assert!(needs_tray_autostart_migration(&y("ui:\n  autostart_initialized: true\n  autostart_tray_v: \"1\"\n")));
        assert!(!needs_tray_autostart_migration(&y("ui:\n  autostart_initialized: true\n  autostart_tray_v: 1\n")));
        assert!(!needs_tray_autostart_migration(&y("ui:\n  autostart_initialized: false\n")));
        assert!(!needs_tray_autostart_migration(&y("ui:\n  onboarded: true\n")));
        assert!(!needs_tray_autostart_migration(&Value::Null));
    }

    #[test]
    fn agent_start_if_desired_places_flag_right_after_start() {
        let a = agent_start_if_desired_args("C:/r x", "C:/r x/config.yaml");
        assert_eq!(
            a,
            vec!["start", "--if-desired", "--root", "C:/r x", "--config", "C:/r x/config.yaml"]
        );
        assert_eq!(a[1], "--if-desired");
        // 原 agent_start_args 不带 --if-desired
        assert!(!agent_start_args("C:/r", "C:/r/config.yaml").contains(&"--if-desired".to_string()));
    }

    #[test]
    fn tray_autostart_mode_and_event_name() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(tray_autostart_mode(&s(&["app.exe", "--tray"])));
        assert!(tray_autostart_mode(&s(&["app.exe", "--tray", "--root", "D:/r"])));
        assert!(!tray_autostart_mode(&s(&["app.exe"])));
        assert!(!tray_autostart_mode(&s(&["app.exe", "--tray-only", "--selftest"])));

        let a = single_instance_event_name(Path::new("C:/Users/Alice/room-watch"));
        let b = single_instance_event_name(Path::new("c:\\users\\alice\\room-watch\\"));
        assert_eq!(a, b, "event 名大小写/斜杠归一");
        assert!(a.starts_with("Local\\room-watch-show-"), "{a}");
        let m = single_instance_mutex_name(Path::new("C:/Users/Alice/room-watch"));
        assert_ne!(a, m, "event 与 mutex 名不能相同");
        assert_eq!(a.rsplit('-').next(), m.rsplit('-').next(), "同一 root 哈希后缀");
        assert_ne!(a, single_instance_event_name(Path::new("C:/Users/Bob/room-watch")));
    }

    #[test]
    fn t4_mark_person_family_guest_known_write_distinct_kinds() {
        let root = fixture("t4_kinds");
        let st = AppState::new(root.clone());
        let r1 = mark_person_impl(&st, &MarkPersonReq {
            person_id: 1, cluster_id: 1, action: "name".into(), name: Some("妈妈".into()), kind: Some("family".into()), embedding_id: None,
        }).unwrap();
        assert!(r1.ok);
        let r2 = mark_person_impl(&st, &MarkPersonReq {
            person_id: 3, cluster_id: 3, action: "name".into(), name: Some("访客甲".into()), kind: Some("guest".into()), embedding_id: None,
        }).unwrap();
        assert!(r2.ok);
        let r3 = mark_person_impl(&st, &MarkPersonReq {
            person_id: 2, cluster_id: 2, action: "name".into(), name: Some("老熟人".into()), kind: Some("known".into()), embedding_id: None,
        }).unwrap();
        assert!(r3.ok);

        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        let k1: String = conn.query_row("SELECT kind FROM persons WHERE id=1", [], |r| r.get(0)).unwrap();
        assert_eq!(k1, "family", "family 标记必须写 persons.kind=family");
        let k3: String = conn.query_row("SELECT kind FROM persons WHERE id=3", [], |r| r.get(0)).unwrap();
        assert_eq!(k3, "guest", "guest 标记必须写 persons.kind=guest");

        let file = load_template_file(&root.join("data/identity/templates.json")).unwrap();
        assert!(file.templates.iter().any(|t| t.name == "妈妈" && t.kind == "family"), "family 标记模板 kind 应为 family");
        assert!(file.templates.iter().any(|t| t.name == "访客甲" && t.kind == "guest"), "guest 标记模板 kind 应为 guest");
        assert!(file.templates.iter().any(|t| t.name == "老熟人" && t.kind == "known"), "显式 known 模板 kind 仍为 known");
        assert_eq!(PersonKind::from_str("family").map(|k| k.as_str()), Some("family"));
        assert_eq!(PersonKind::from_str("guest").map(|k| k.as_str()), Some("guest"));
        cleanup(&root);
    }

    #[test]
    fn t4_mark_person_restore_action_restores_ignored_and_cleans_old_templates() {
        let root = fixture("t4_restore");
        let st = AppState::new(root.clone());
        // 先把 person 1 标记为 known「旧名」生成模板，再忽略
        mark_person_impl(&st, &MarkPersonReq {
            person_id: 1, cluster_id: 1, action: "name".into(), name: Some("旧名".into()), kind: Some("known".into()), embedding_id: None,
        }).unwrap();
        mark_person_impl(&st, &MarkPersonReq { person_id: 1, cluster_id: 1, action: "ignore".into(), ..Default::default() }).unwrap();

        let res = mark_person_impl(&st, &MarkPersonReq {
            person_id: 1, cluster_id: 1, action: "restore".into(), ..Default::default()
        }).expect("restore 应成功");
        assert!(res.ok);
        assert_eq!(res.action, "restore");
        let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
        let (kind, name): (String, Option<String>) = conn.query_row("SELECT kind, name FROM persons WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(kind, "stranger");
        assert!(name.is_none(), "restore 后 name 应为 NULL");
        drop(conn);
        let file = load_template_file(&root.join("data/identity/templates.json")).unwrap();
        assert!(!file.templates.iter().any(|t| t.name == "旧名"), "restore 必须清理旧名残留模板");

        // 非 ignored/blocked（当前已是 stranger）再 restore 应 Err
        assert!(mark_person_impl(&st, &MarkPersonReq {
            person_id: 1, cluster_id: 1, action: "restore".into(), ..Default::default()
        }).is_err(), "非 ignored/blocked 无需恢复应返回 Err");

        // blocked 也可恢复
        mark_person_impl(&st, &MarkPersonReq { person_id: 3, cluster_id: 3, action: "block".into(), ..Default::default() }).unwrap();
        let rb = mark_person_impl(&st, &MarkPersonReq {
            person_id: 3, cluster_id: 3, action: "restore".into(), ..Default::default()
        }).expect("blocked restore 应成功");
        assert!(rb.ok);
        cleanup(&root);
    }

    #[test]
    fn t4_mark_family_guest_template_store_hits_enum_kind() {
        let root = fixture("t4_enum_kind");
        let st = AppState::new(root.clone());
        mark_person_impl(&st, &MarkPersonReq {
            person_id: 1, cluster_id: 1, action: "name".into(), name: Some("妈妈".into()), kind: Some("family".into()), embedding_id: None,
        }).unwrap();
        mark_person_impl(&st, &MarkPersonReq {
            person_id: 3, cluster_id: 3, action: "name".into(), name: Some("小陈".into()), kind: Some("guest".into()), embedding_id: None,
        }).unwrap();
        let file = load_template_file(&root.join("data/identity/templates.json")).unwrap();
        let store = template_store_from_file(&file).unwrap();
        let c1_emb = {
            let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
            collect_cluster_embeddings(&conn, 1).unwrap().remove(0).0
        };
        let c3_emb = {
            let conn = Connection::open(root.join("var/db/vision.db")).unwrap();
            collect_cluster_embeddings(&conn, 3).unwrap().remove(0).0
        };
        assert_eq!(store.best_match(&c1_emb).unwrap().1, PersonKind::Family);
        assert_eq!(store.best_match(&c3_emb).unwrap().1, PersonKind::Guest);
        assert_eq!(PersonKind::Family.as_str(), "family");
        assert_eq!(PersonKind::Guest.as_str(), "guest");
        cleanup(&root);
    }

    #[test]
    fn t5_template_belongs_to_person_rules() {
        let base = TemplateEntry {
            name: "张三".into(), kind: "family".into(), variant: "v".into(), emb: vec![1.0; EMBED_DIM],
            cluster_id: None, person_id: None, embedding_id: None,
        };
        // 显式归属当前 pid → true
        assert!(template_belongs_to_person(&TemplateEntry { person_id: Some(7), ..base.clone() }, 7, None, None, "family"));
        // 显式归属其它 pid → false（即使同名、同 cluster、旧名 kind 全中也不误判）
        let other = TemplateEntry { person_id: Some(99), cluster_id: Some(5), ..base.clone() };
        assert!(!template_belongs_to_person(&other, 7, Some(5), Some("张三"), "family"));
        // 无归属旧模板：按 cluster_id 命中
        let by_cid = TemplateEntry { cluster_id: Some(5), ..base.clone() };
        assert!(template_belongs_to_person(&by_cid, 7, Some(5), None, "stranger"));
        assert!(!template_belongs_to_person(&by_cid, 7, Some(6), None, "stranger"));
        // 无归属旧模板：旧名 + known/family/guest 互通，owner 与其它 kind 严格匹配
        let legacy_k = TemplateEntry { kind: "known".into(), ..base.clone() };
        assert!(template_belongs_to_person(&legacy_k, 7, None, Some("张三"), "family"));
        assert!(template_belongs_to_person(&legacy_k, 7, None, Some("张三"), "known"));
        assert!(template_belongs_to_person(&legacy_k, 7, None, Some("张三"), "guest"));
        assert!(!template_belongs_to_person(&legacy_k, 7, None, Some("李四"), "family"));
        assert!(!template_belongs_to_person(&legacy_k, 7, None, Some("张三"), "owner"));
        assert!(!template_belongs_to_person(&legacy_k, 7, None, Some("张三"), "stranger"));
        let legacy_owner = TemplateEntry { kind: "owner".into(), ..base.clone() };
        assert!(template_belongs_to_person(&legacy_owner, 7, None, Some("张三"), "owner"));
        assert!(!template_belongs_to_person(&legacy_owner, 7, None, Some("张三"), "family"));
        // 空旧名不按名字匹配
        assert!(!template_belongs_to_person(&base, 7, None, Some("  "), "family"));
        assert!(!template_belongs_to_person(&base, 7, None, None, "family"));
    }

    #[test]
    fn t5_cosine_similarity_edge_cases() {
        assert!((cosine_similarity(&[1.0, 2.0], &[1.0, 2.0]) - 1.0).abs() < 1e-6);
        assert!(cosine_similarity(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        assert_eq!(cosine_similarity(&[], &[]), 0.0);
        assert_eq!(cosine_similarity(&[1.0], &[1.0, 0.0]), 0.0);
        assert_eq!(cosine_similarity(&[0.0, 0.0], &[0.0, 0.0]), 0.0);
    }

    #[test]
    fn t5_template_json_legacy_and_owned_load_in_template_store() {
        let root = temp_root("tpl_json_compat");
        let legacy_path = root.join("legacy.json");
        let e0 = emb_blob_to_embedding(&emb_blob(123)).0;
        let legacy_json = serde_json::json!({
            "templates": [{"name": "旧模板", "kind": "family", "variant": "base", "emb": e0.to_vec()}]
        });
        fs::write(&legacy_path, serde_json::to_string(&legacy_json).unwrap()).unwrap();
        let f_old = load_template_file(&legacy_path).unwrap();
        assert_eq!(f_old.templates.len(), 1);
        assert_eq!((f_old.templates[0].cluster_id, f_old.templates[0].person_id, f_old.templates[0].embedding_id), (None, None, None));
        let s_old = template_store_from_file(&f_old).unwrap();
        assert_eq!(s_old.best_match(&emb_blob_to_embedding(&emb_blob(123))).map(|m| (m.0, m.1)), Some(("旧模板".to_string(), PersonKind::Family)));

        let owned_path = root.join("owned.json");
        let f_new = TemplateFile {
            templates: vec![TemplateEntry {
                name: "新归属".into(), kind: "guest".into(), variant: "v1".into(), emb: e0.to_vec(),
                cluster_id: Some(3), person_id: Some(9), embedding_id: Some(44),
            }],
        };
        save_template_file(&owned_path, &f_new).unwrap();
        let loaded = load_template_file(&owned_path).unwrap();
        assert_eq!(loaded.templates[0].cluster_id, Some(3));
        assert_eq!(loaded.templates[0].person_id, Some(9));
        assert_eq!(loaded.templates[0].embedding_id, Some(44));
        let s_new = template_store_from_file(&loaded).unwrap();
        assert_eq!(s_new.templates.len(), 1);
        assert_eq!(s_new.templates[0].name, "新归属");
        assert_eq!(s_new.templates[0].kind, PersonKind::Guest);
        let m = s_new.best_match(&emb_blob_to_embedding(&emb_blob(123))).unwrap();
        assert_eq!((m.0.as_str(), m.1), ("新归属", PersonKind::Guest));
        assert!(m.2 > 0.99);
        cleanup(&root);
    }
}


// ---------------------------------------------------------------- T7 model rebase / scope / update config

/// 后台静默自动检查更新是否开启：读 `cfg.update.enabled`，未设置或非布尔默认 false（尊重模板 enabled:false）。
pub fn auto_update_check_enabled(cfg: &AppConfig) -> bool {
    cfg.update
        .as_ref()
        .and_then(|v| v.get("enabled"))
        .and_then(|b| b.as_bool())
        .unwrap_or(false)
}

fn yaml_path_get_mut<'a>(mut v: &'a mut serde_yaml::Value, keys: &[&str]) -> Option<&'a mut serde_yaml::Value> {
    for k in keys {
        let map = v.as_mapping_mut()?;
        v = map.get_mut(serde_yaml::Value::String((*k).to_string()))?;
    }
    Some(v)
}

/// 安装目录变更后的模型路径自动重定位：仅处理默认模板涉及的 5 个模型键；
/// 当前路径已存在则不动；不存在且 `tool_dir/models/<文件名>` 存在则改指当前安装目录模型，返回修改计数。
pub fn rebase_model_paths_in_doc(doc: &mut serde_yaml::Value, tool_dir: &Path) -> usize {
    const MODEL_KEYS: &[&[&str]] = &[
        &["vision", "models", "det"],
        &["vision", "models", "rec"],
        &["vision", "models", "lite_det"],
        &["vision", "models", "lite_rec"],
        &["detector", "onnx_model"],
    ];
    let mut count = 0usize;
    for key_path in MODEL_KEYS {
        let Some(val) = yaml_path_get_mut(doc, key_path) else { continue };
        let Some(s) = val.as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else { continue };
        let p = Path::new(&s);
        if p.is_file() {
            continue;
        }
        let Some(fname) = p.file_name() else { continue };
        if fname.is_empty() {
            continue;
        }
        let candidate = tool_dir.join("models").join(fname);
        if candidate.is_file() {
            *val = serde_yaml::Value::String(candidate.to_string_lossy().replace('\\', "/"));
            count += 1;
        }
    }
    count
}

/// 对已存在的 `config.yaml` 执行模型路径重定位并在有改动时写回（保留 UTF-8 BOM 有无与原 CRLF/LF 行尾）。
pub fn rebase_model_paths_in_config_file(config_path: &Path, tool_dir: &Path) -> Result<usize, String> {
    if !config_path.is_file() {
        return Ok(0);
    }
    let raw = fs::read(config_path).map_err(|e| format!("读取 {} 失败：{e}", config_path.display()))?;
    let has_bom = raw.starts_with(b"\xef\xbb\xbf");
    let text = String::from_utf8(raw).map_err(|_| format!("{} 不是 UTF-8 编码，跳过重定位", config_path.display()))?;
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let use_crlf = body.contains("\r\n");
    let mut doc: serde_yaml::Value = serde_yaml::from_str(body).map_err(|e| format!("解析 {} 失败：{e}", config_path.display()))?;
    let n = rebase_model_paths_in_doc(&mut doc, tool_dir);
    if n == 0 {
        return Ok(0);
    }
    let mut out = serde_yaml::to_string(&doc).map_err(|e| format!("序列化配置失败：{e}"))?;
    if use_crlf {
        out = out.replace('\n', "\r\n");
    }
    if has_bom {
        out.insert(0, '\u{feff}');
    }
    fs::write(config_path, out.as_bytes()).map_err(|e| format!("写回 {} 失败：{e}", config_path.display()))?;
    Ok(n)
}

/// 敏感非媒体状态/配置文件：绝不可作为 WebView 媒体资产放行（即使知道完整路径也不应通过目录 scope 读到）。
pub fn is_sensitive_non_media_state_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(name.as_str(), "templates.json" | "status.json" | "desired_state.json" | "update_relaunch")
}

/// 判断是否为 `<root>/var/state` 下允许展示的向导预览图（probe_*.jpg / enroll_shot.jpg），且非敏感文件。
pub fn is_allowed_preview_state_media(path: &Path, preview_dir: &Path) -> bool {
    let (Some(norm), Some(base)) = (normalize_lexical(path), normalize_lexical(preview_dir)) else {
        return false;
    };
    if !is_under(&base, &norm) || is_sensitive_non_media_state_file(&norm) {
        return false;
    }
    let name = norm.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    name == "enroll_shot.jpg" || (name.starts_with("probe_") && name.ends_with(".jpg"))
}

#[cfg(test)]
mod t7_tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rw-t7-lib-{tag}-{}-{}", std::process::id(), now_ms()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rebase_model_paths_relocates_only_broken_paths() {
        let base = tmp_root("rebase");
        let old_tool = base.join("old_tool");
        let new_tool = base.join("new tool");
        fs::create_dir_all(old_tool.join("models")).unwrap();
        fs::create_dir_all(new_tool.join("models")).unwrap();
        for name in ["det_10g.onnx", "lite_rec.onnx"] {
            fs::write(new_tool.join("models").join(name), b"fake-onnx").unwrap();
        }
        let custom_rec = base.join("custom").join("my_rec.onnx");
        fs::create_dir_all(custom_rec.parent().unwrap()).unwrap();
        fs::write(&custom_rec, b"custom").unwrap();

        let old_det = old_tool.join("models/det_10g.onnx").to_string_lossy().replace('\\', "/");
        let old_lite = old_tool.join("models/lite_rec.onnx").to_string_lossy().replace('\\', "/");
        let old_missing = old_tool.join("models/yolov8n.onnx").to_string_lossy().replace('\\', "/");
        let custom_str = custom_rec.to_string_lossy().replace('\\', "/");
        let yaml_text = format!(
            "vision:\n  models:\n    det: {old_det}\n    rec: {custom_str}\n    lite_rec: {old_lite}\ndetector:\n  onnx_model: {old_missing}\n"
        );
        let mut doc: serde_yaml::Value = serde_yaml::from_str(&yaml_text).unwrap();
        let changed = rebase_model_paths_in_doc(&mut doc, &new_tool);
        assert_eq!(changed, 2, "det 与 lite_rec 两项应被重定位，rec 自定义有效不动，onnx_model 新目录无模型不动");

        let expected_det = new_tool.join("models/det_10g.onnx").to_string_lossy().to_string();
        let got_det = doc["vision"]["models"]["det"].as_str().unwrap();
        assert_eq!(PathBuf::from(got_det), PathBuf::from(&expected_det), "{got_det}");
        assert_eq!(doc["vision"]["models"]["rec"].as_str().unwrap(), custom_str);
        assert_eq!(doc["detector"]["onnx_model"].as_str().unwrap(), old_missing);

        let cfg_path = base.join("config.yaml");
        fs::write(&cfg_path, yaml_text.replace('\n', "\r\n")).unwrap();
        let n = rebase_model_paths_in_config_file(&cfg_path, &new_tool).unwrap();
        assert_eq!(n, 2);
        let raw = fs::read_to_string(&cfg_path).unwrap();
        assert!(raw.contains("\r\n"));
        assert!(!raw.replace("\r\n", "").contains('\n'), "不应混入裸 LF");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn asset_scope_sensitive_and_preview_policy() {
        for p in [
            "D:/r/data/identity/templates.json",
            "D:/r/var/state/status.json",
            "D:/r/var/state/desired_state.json",
            "D:/r/var/state/update_relaunch",
        ] {
            assert!(is_sensitive_non_media_state_file(Path::new(p)), "{p} 必须判定为敏感不可媒体放行");
        }
        for p in ["D:/r/data/captures/a.jpg", "D:/r/data/captures/b.mp4", "D:/r/var/state/probe_camera.jpg"] {
            assert!(!is_sensitive_non_media_state_file(Path::new(p)), "{p}");
        }
        let preview = Path::new("D:/r/var/state");
        assert!(is_allowed_preview_state_media(&preview.join("probe_camera.jpg"), preview));
        assert!(is_allowed_preview_state_media(&preview.join("probe_abc.jpg"), preview));
        assert!(is_allowed_preview_state_media(&preview.join("enroll_shot.jpg"), preview));
        assert!(!is_allowed_preview_state_media(&preview.join("status.json"), preview));
        assert!(!is_allowed_preview_state_media(&preview.join("probe_camera.png"), preview));
        assert!(!is_allowed_preview_state_media(Path::new("D:/r/var/other/probe_x.jpg"), preview));

        let main_src = include_str!("main.rs");
        assert!(!main_src.contains("allow_directory(&preview_dir"), "禁止递归放行 var/state");
        let cmd_ctor = format!("Command::new(\"{}{}\")", "c", "md");
        assert!(!main_src.contains(&cmd_ctor), "禁止通过命令解释器打开文件");
        assert!(main_src.contains("ShellExecuteW"), "open_video 应改用 ShellExecuteW");
    }

    #[test]
    fn auto_update_enabled_and_app_settings_flags() {
        let cfg_default: AppConfig = serde_yaml::from_str("{}").unwrap();
        assert!(!auto_update_check_enabled(&cfg_default), "未设置 update.enabled 默认 false");
        let cfg_false: AppConfig = serde_yaml::from_str("update:\n  enabled: false\n").unwrap();
        assert!(!auto_update_check_enabled(&cfg_false));
        let cfg_true: AppConfig = serde_yaml::from_str("update:\n  enabled: true\n").unwrap();
        assert!(auto_update_check_enabled(&cfg_true));

        let base = tmp_root("settings-upd");
        let root = base.join("root");
        let tool = base.join("tool");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&tool).unwrap();
        fs::write(root.join("config.yaml"), "update:\n  enabled: true\n").unwrap();
        let mut st = AppState::new(root.clone()).with_tool_dir(tool.clone());
        let s = get_settings_impl(&st).unwrap();
        assert!(s.update_enabled, "get_settings 应回传 update_enabled=true");

        assert!(!app_info_impl(&st).installed_layout);
        fs::write(tool.join("installed.flag"), b"1").unwrap();
        assert!(app_info_impl(&st).installed_layout, "tool_dir 有 installed.flag 时 installed_layout=true");
        st = st.with_tool_dir(base.join("portable-tool"));
        assert!(!app_info_impl(&st).installed_layout);

        fs::write(root.join("config.yaml"), "update:\n  enabled: false\n").unwrap();
        assert!(!get_settings_impl(&st).unwrap().update_enabled);
        let _ = fs::remove_dir_all(&base);
    }
}
