//! watcher 主循环 + 状态文件 + 日志 + outbox worker。
//!
//! 文件约定（数据根 `--root` 下）：
//! - `var/state/status.json`：运行状态（心跳 ≤ 每 2 秒刷新；本实现每 1 秒）
//! - `var/state/last_exit.json`：退出原因（reason=graceful|source_error|camera_error|config_error|panic）
//! - `var/state/stop.request`：停止请求（watcher 优雅退出时消费删除）
//! - `var/state/paused`：用户暂停标记（stop 写入、start 清除；guardian 见之不再拉起）
//! - `var/logs/agent.log`：运行日志（超过 2MB 滚动为 `agent.log.old`）
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rw_core::config::{channel_events_enabled, effective_channels, load_config_with_root, AppConfig, NotifyConfig};
use rw_core::notify::build_channel;
use rw_core::notify::http::UreqTransport;
use rw_core::notify::{iso8601_utc, Message, Transport};
use rw_core::outbox::{DeliveryResult, Outbox};
use rw_core::paths::DataPaths;
use rw_media::capture::open_source;
use rw_media::gate::{is_busy, MotionGate};
use rw_media::snapshot::LocalStamp;
use rw_media::{Detection, Frame, FrameSource, MediaConfig, Recorder, TriggerTracker, YoloDetector};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_yaml::Value as Yaml;

use crate::pipeline::{FrameRecognizer, Pipeline, TriggerInput, TriggerRecorder, VisionRecognizer};
use crate::VERSION;

pub const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const STATUS_INTERVAL_MS: u64 = 1000;

// ---------------------------------------------------------------- 跨进程命名互斥体（guard / watch 单实例）

/// 规范化 root 路径（去掉 `.`/`..`，统一分隔符并转小写）后按 FNV-1a 哈希生成互斥体名。
pub fn role_mutex_name(role: &str, root: &Path) -> String {
    let mut norm = PathBuf::new();
    for c in root.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                norm.pop();
            }
            _ => norm.push(c.as_os_str()),
        }
    }
    let key = norm.to_string_lossy().replace('\\', "/");
    let key = if cfg!(windows) { key.to_lowercase() } else { key };
    let key = key.trim_end_matches('/');
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("Local\\room-watch-{role}-{h:016x}")
}

/// 命名互斥体句柄守卫：保持句柄存活即占住互斥体，Drop 时 CloseHandle。
pub struct NamedMutex {
    handle: usize,
    acquired: bool,
}

impl NamedMutex {
    pub fn acquired(&self) -> bool {
        self.acquired
    }
}

impl Drop for NamedMutex {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.handle != 0 {
            unsafe {
                kernel32_close_handle(self.handle);
            }
            self.handle = 0;
        }
    }
}

#[cfg(windows)]
unsafe fn kernel32_close_handle(h: usize) {
    #[link(name = "kernel32")]
    extern "system" {
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }
    CloseHandle(h as *mut core::ffi::c_void);
}

/// 尝试抢占命名互斥体；`CreateMutexW` 本身失败时 fail-open（不误伤监控可用性）。
#[cfg(windows)]
pub fn acquire_named_mutex(name: &str) -> NamedMutex {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(attrs: *mut core::ffi::c_void, initial_owner: i32, name: *const u16) -> *mut core::ffi::c_void;
        fn GetLastError() -> u32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    let wide: Vec<u16> = std::ffi::OsStr::new(name).encode_wide().chain(std::iter::once(0)).collect();
    unsafe {
        let h = CreateMutexW(std::ptr::null_mut(), 0, wide.as_ptr());
        if h.is_null() {
            return NamedMutex { handle: 0, acquired: true };
        }
        let err = GetLastError();
        NamedMutex { handle: h as usize, acquired: err != ERROR_ALREADY_EXISTS }
    }
}

#[cfg(not(windows))]
pub fn acquire_named_mutex(_name: &str) -> NamedMutex {
    NamedMutex { handle: 0, acquired: true }
}

/// 触发事件过滤：仅当 tracker 本轮完成连续帧确认且距上次触发已过冷却期才发事件。
pub fn should_emit_trigger(entered: bool, last_trigger_s: Option<f64>, now_s: f64, cooldown_seconds: f64) -> bool {
    let cooldown_ok = last_trigger_s.map(|t| now_s - t >= cooldown_seconds).unwrap_or(true);
    entered && cooldown_ok
}

// ---------------------------------------------------------------- 状态文件模型

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StatusFile {
    pub pid: u32,
    pub started_at: String,
    pub started_ms: i64,
    pub heartbeat_at: String,
    pub heartbeat_ms: i64,
    /// running | stopped | error
    pub state: String,
    pub source: String,
    pub frames: u64,
    pub events_today: u64,
    pub last_event_at: Option<String>,
    pub last_error: Option<String>,
    pub dry_run: bool,
    pub recording: bool,
    pub version: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LastExitFile {
    pub reason: String,
    pub at: String,
    pub at_ms: i64,
    pub code: i32,
    pub frames: u64,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MarkerFile {
    pub at_ms: i64,
    pub at: String,
}

#[derive(Debug, Clone)]
pub struct ExitOutcome {
    pub code: i32,
    pub reason: String,
    pub detail: Option<String>,
}

pub fn iso(ts_ms: i64) -> String {
    iso8601_utc(ts_ms)
}

pub fn state_dir(root: &Path) -> PathBuf {
    DataPaths::new(root).state_dir()
}
pub fn status_path(root: &Path) -> PathBuf {
    state_dir(root).join("status.json")
}
pub fn last_exit_path(root: &Path) -> PathBuf {
    state_dir(root).join("last_exit.json")
}
pub fn stop_request_path(root: &Path) -> PathBuf {
    state_dir(root).join("stop.request")
}
pub fn paused_path(root: &Path) -> PathBuf {
    state_dir(root).join("paused")
}
pub fn guardian_history_path(root: &Path) -> PathBuf {
    state_dir(root).join("guardian_history.jsonl")
}

/// 用户期望监控开启的持久化状态（`start` 写 true；`stop` / guardian 正常停止写 false）。
pub fn desired_state_path(root: &Path) -> PathBuf {
    state_dir(root).join("desired_state.json")
}

/// guardian 进程 pid 文件（纯文本 pid）。
pub fn guardian_pid_path(root: &Path) -> PathBuf {
    state_dir(root).join("guardian.pid")
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub struct DesiredState {
    pub desired: bool,
    pub updated_ms: i64,
}

/// 读期望状态：文件缺失 / 损坏 → false。
pub fn read_desired(root: &Path) -> bool {
    fs::read_to_string(desired_state_path(root))
        .ok()
        .and_then(|s| serde_json::from_str::<DesiredState>(&s).ok())
        .map(|d| d.desired)
        .unwrap_or(false)
}

/// 原子写期望状态（tmp + rename，自动创建 state_dir）。
pub fn write_desired(root: &Path, desired: bool) -> std::io::Result<()> {
    let path = desired_state_path(root);
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("tmp");
    let body = serde_json::to_string_pretty(&DesiredState { desired, updated_ms: rw_core::now_ms() })
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    fs::write(&tmp, body)?;
    fs::rename(&tmp, &path)
}

pub fn write_guardian_pid(root: &Path, pid: u32) -> std::io::Result<()> {
    let path = guardian_pid_path(root);
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    fs::write(&path, pid.to_string())
}

pub fn read_guardian_pid(root: &Path) -> Option<u32> {
    fs::read_to_string(guardian_pid_path(root)).ok()?.trim().parse::<u32>().ok()
}

/// 仅当文件里仍是该 pid 时删除（避免误删新 guardian 写的 pid 文件）。
pub fn remove_guardian_pid_if(root: &Path, pid: u32) {
    if read_guardian_pid(root) == Some(pid) {
        let _ = fs::remove_file(guardian_pid_path(root));
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, v: &T) -> Result<(), String> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {e}", p.display()))?;
    }
    let tmp = path.with_extension("tmp");
    let s = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    fs::write(&tmp, s).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
}

pub fn write_status(path: &Path, st: &StatusFile) -> Result<(), String> {
    let mut clean = st.clone();
    clean.source = rw_core::redact::redact_url(&clean.source);
    clean.last_error = clean.last_error.as_deref().map(rw_core::redact::redact_text_urls);
    clean.detail = clean.detail.as_deref().map(rw_core::redact::redact_text_urls);
    write_json_atomic(path, &clean)
}

pub fn read_status(path: &Path) -> Option<StatusFile> {
    let s = fs::read_to_string(path).ok()?;
    serde_json::from_str(&s).ok()
}

pub fn write_last_exit(path: &Path, ex: &LastExitFile) -> Result<(), String> {
    let mut clean = ex.clone();
    clean.detail = clean.detail.as_deref().map(rw_core::redact::redact_text_urls);
    write_json_atomic(path, &clean)
}

pub fn read_last_exit(path: &Path) -> Option<LastExitFile> {
    let s = fs::read_to_string(path).ok()?;
    serde_json::from_str(&s).ok()
}

fn write_marker(path: &Path, at_ms: i64) -> Result<(), String> {
    write_json_atomic(path, &MarkerFile { at_ms, at: iso(at_ms) })
}

fn read_marker(path: &Path) -> Option<MarkerFile> {
    let s = fs::read_to_string(path).ok()?;
    serde_json::from_str(&s).ok()
}

/// 写停止请求文件（由 `stop` 命令调用）。
pub fn request_stop(root: &Path) -> Result<MarkerFile, String> {
    let now = rw_core::now_ms();
    write_marker(&stop_request_path(root), now)?;
    Ok(MarkerFile { at_ms: now, at: iso(now) })
}

pub fn stop_requested(root: &Path) -> bool {
    stop_request_path(root).exists()
}

/// watcher 优雅退出后消费停止请求（删除文件）。
pub fn consume_stop_request(root: &Path) {
    let _ = fs::remove_file(stop_request_path(root));
}

pub fn clear_stop_request(root: &Path) {
    let _ = fs::remove_file(stop_request_path(root));
}

/// 写 paused 标记（`stop` 调用；用户暂停状态）。
pub fn set_paused(root: &Path) -> Result<(), String> {
    write_marker(&paused_path(root), rw_core::now_ms())
}

pub fn clear_paused(root: &Path) {
    let _ = fs::remove_file(paused_path(root));
}

pub fn is_paused(root: &Path) -> bool {
    paused_path(root).exists()
}

pub fn paused_marker(root: &Path) -> Option<MarkerFile> {
    read_marker(&paused_path(root))
}

/// 心跳新鲜判定：`now - heartbeat <= stale_after_seconds`。
pub fn is_heartbeat_fresh(now_ms: i64, heartbeat_ms: i64, stale_after_seconds: u64) -> bool {
    if heartbeat_ms <= 0 {
        return false;
    }
    now_ms.saturating_sub(heartbeat_ms) <= (stale_after_seconds as i64) * 1000
}

// ---------------------------------------------------------------- 日志

#[derive(Clone)]
pub struct Logger {
    path: PathBuf,
    max_bytes: u64,
}

impl Logger {
    pub fn new(path: PathBuf, max_bytes: u64) -> Self {
        Self { path, max_bytes: max_bytes.max(1024) }
    }

    pub fn info(&self, msg: &str) {
        self.write("INFO", msg);
    }
    pub fn warn(&self, msg: &str) {
        self.write("WARN", msg);
    }
    pub fn error(&self, msg: &str) {
        self.write("ERROR", msg);
    }

    fn write(&self, level: &str, msg: &str) {
        if let Some(p) = self.path.parent() {
            let _ = fs::create_dir_all(p);
        }
        if fs::metadata(&self.path).map(|m| m.len() >= self.max_bytes).unwrap_or(false) {
            let old = self.path.with_extension("log.old");
            let _ = fs::remove_file(&old);
            let _ = fs::rename(&self.path, &old);
        }
        let safe_msg = rw_core::redact::redact_text_urls(msg);
        let line = format!("[{}] [{level}] {safe_msg}\n", iso(rw_core::now_ms()));
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

// ---------------------------------------------------------------- 配置聚合

#[derive(Debug, Clone)]
pub struct AgentSettings {
    pub root: PathBuf,
    pub config_path: PathBuf,
    pub source: String,
    pub dry_run: bool,
    pub max_frames: Option<u64>,
    pub app: AppConfig,
    pub media: MediaConfig,
    pub reconnect_seconds: f64,
    pub reconnect_max_seconds: f64,
    /// 最近一次检测后录像继续保留的秒数（record.idle_stop_seconds / hold_seconds / 默认 8）
    pub hold_seconds: f64,
    /// 同一次在场重复触发的冷却秒数（detector.cooldown_seconds / 默认 30）
    pub cooldown_seconds: f64,
    /// 心跳过期阈值（health.stale_after_seconds → heartbeat.stale_after_seconds → 默认 120）
    pub stale_after_seconds: u64,
    pub restart_delay_seconds: f64,
    pub max_backoff_seconds: f64,
    /// `voice` 段（P2d：SAPI 语音播报）
    pub voice: rw_aux::voice::VoiceConfig,
    /// 外部心跳（P2d：`monitor.heartbeat_url` + `heartbeat.interval_minutes`）
    pub heartbeat: rw_aux::heartbeat::HeartbeatConfig,
}

fn yaml_f64(v: Option<&Yaml>, key: &str, default: f64) -> f64 {
    v.and_then(|x| x.get(key))
        .and_then(|x| x.as_f64().or_else(|| x.as_u64().map(|n| n as f64)).or_else(|| x.as_i64().map(|n| n as f64)))
        .unwrap_or(default)
}

fn yaml_u64(v: Option<&Yaml>, key: &str, default: u64) -> u64 {
    v.and_then(|x| x.get(key))
        .and_then(|x| x.as_u64().or_else(|| x.as_i64().map(|n| n.max(0) as u64)))
        .unwrap_or(default)
}

fn yaml_str(v: Option<&Yaml>, key: &str) -> Option<String> {
    v.and_then(|x| x.get(key)).and_then(|x| x.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// 从 AppConfig 透传段重建 MediaConfig（委托共享函数，相对路径按数据根归一）。
pub fn media_config_from(app: &AppConfig, root: &Path) -> Result<MediaConfig, String> {
    rw_media::media_config_from_app(app, root)
}

/// 相对本地 camera.source 解析：非 scheme 的相对视频路径（含裸文件名/子目录，即使暂未挂载）无条件落在 root 下；
/// 其它相对路径在 root 下存在时解析；scheme（rtsp/images/ffmpeg/device 等）与盘符绝对路径不变。
fn resolve_local_camera_source(root: &Path, source: &str) -> String {
    let s = source.trim();
    if s.is_empty() || s.chars().any(|c| c.is_control()) {
        return s.to_string();
    }
    if let Some(colon) = s.find(':') {
        if colon > 1 && s[..colon].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
            return s.to_string();
        }
    }
    let p = Path::new(s);
    if p.is_absolute() {
        return s.to_string();
    }
    let joined = root.join(s);
    let video_ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "mp4" | "mkv" | "avi" | "mov" | "flv" | "wmv" | "ts" | "webm"))
        .unwrap_or(false);
    if video_ext || joined.exists() {
        return joined.to_string_lossy().to_string();
    }
    s.to_string()
}

/// 采集源打开成功日志行：RTSP 等 URL 先掩码 userinfo 密码再落盘。
fn capture_opened_log_line(source: &str) -> String {
    format!("capture source opened: {}", rw_media::capture::redact_source_text(source))
}

pub fn load_agent_settings(
    root: &Path,
    config_path: &Path,
    source_override: Option<String>,
    dry_run: bool,
    max_frames: Option<u64>,
) -> Result<AgentSettings, String> {
    if !config_path.is_file() {
        return Err(format!("找不到配置文件: {}", config_path.display()));
    }
    let app = rw_core::load_config_with_root(config_path, Some(root))?;
    let media = media_config_from(&app, root)?;
    let camera = app.camera.as_ref();
    let source = resolve_local_camera_source(
        root,
        &source_override
            .filter(|s| !s.trim().is_empty())
            .or_else(|| yaml_str(camera, "source"))
            .unwrap_or_else(|| format!("device:{}", yaml_u64(camera, "index", 0))),
    );
    let record = app.record.as_ref();
    let hold_seconds = yaml_f64(record, "idle_stop_seconds", yaml_f64(record, "hold_seconds", 8.0)).max(0.0);
    let stale_after_seconds = app
        .health
        .as_ref()
        .and_then(|h| h.get("stale_after_seconds"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            app.heartbeat
                .as_ref()
                .and_then(|h| h.get("stale_after_seconds"))
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(120)
        .max(1);
    Ok(AgentSettings {
        root: root.to_path_buf(),
        config_path: config_path.to_path_buf(),
        source,
        dry_run,
        max_frames,
        reconnect_seconds: yaml_f64(camera, "reconnect_seconds", 3.0).max(0.05),
        reconnect_max_seconds: yaml_f64(camera, "reconnect_max_seconds", 60.0).max(0.05),
        hold_seconds,
        cooldown_seconds: yaml_f64(app.detector.as_ref(), "cooldown_seconds", 30.0).max(0.0),
        stale_after_seconds,
        restart_delay_seconds: yaml_f64(app.guardian.as_ref(), "restart_delay_seconds", 2.0).max(0.05),
        max_backoff_seconds: yaml_f64(app.guardian.as_ref(), "max_backoff_seconds", 900.0).max(0.05),
        voice: rw_aux::voice::VoiceConfig::from_app_config(&app),
        heartbeat: rw_aux::heartbeat::HeartbeatConfig::from_app_config(&app),
        app,
        media,
    })
}

// ---------------------------------------------------------------- 语音配置热重载（可测纯状态机）

type FileFp = (PathBuf, Option<u64>, Option<u64>);

#[derive(Default)]
pub struct VoiceReloadState {
    last_good_fp: Option<Vec<FileFp>>,
    last_bad_fp: Option<Vec<FileFp>>,
}

#[derive(Debug)]
pub enum VoiceReloadEvent {
    Changed(rw_aux::voice::VoiceConfig),
    Unchanged,
    Failed(String),
    SkippedFailed,
}

/// 主配置文件 + 同目录 `config.local.yaml` 的 mtime（ns）+ len 指纹。
pub fn voice_config_files_fingerprint(config_path: &Path) -> Vec<FileFp> {
    let dir = config_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    [config_path.to_path_buf(), dir.join(rw_core::config::LOCAL_NAME)]
        .into_iter()
        .map(|p| {
            let meta = fs::metadata(&p).ok();
            let len = meta.as_ref().map(|m| m.len());
            let mtime = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as u64);
            (p, mtime, len)
        })
        .collect()
}

/// 指纹变化时调用 `loader`；失败保留旧配置且同一失败指纹只报告一次 Failed，修复（指纹再变）后重试。
pub fn poll_voice_config<F>(
    config_path: &Path,
    state: &mut VoiceReloadState,
    mut loader: F,
) -> VoiceReloadEvent
where
    F: FnMut() -> Result<rw_aux::voice::VoiceConfig, String>,
{
    let fp = voice_config_files_fingerprint(config_path);
    if state.last_good_fp.as_ref() == Some(&fp) {
        return VoiceReloadEvent::Unchanged;
    }
    if state.last_bad_fp.as_ref() == Some(&fp) {
        return VoiceReloadEvent::SkippedFailed;
    }
    match loader() {
        Ok(cfg) => {
            state.last_good_fp = Some(fp);
            state.last_bad_fp = None;
            VoiceReloadEvent::Changed(cfg)
        }
        Err(e) => {
            state.last_bad_fp = Some(fp);
            VoiceReloadEvent::Failed(e)
        }
    }
}

/// 运行期共享的通知配置句柄（watcher 主线程与 outbox worker 共享；读写锁不跨 HTTP/await 持有）。
pub type SharedNotifyConfig = std::sync::Arc<std::sync::RwLock<NotifyConfig>>;

/// 通知配置热重载状态（仿 `VoiceReloadState`：好/坏指纹去重）。
#[derive(Default)]
pub struct NotifyReloadState {
    last_good_fp: Option<Vec<FileFp>>,
    last_bad_fp: Option<Vec<FileFp>>,
}

#[derive(Debug)]
pub enum NotifyReloadEvent {
    Changed(NotifyConfig),
    Unchanged,
    Failed(String),
    SkippedFailed,
}

/// 主配置或 `config.local.yaml` 指纹变化时加载最新 `NotifyConfig`；坏配置保留旧指纹且同坏指纹只报一次错。
pub fn poll_notify_config<F>(
    config_path: &Path,
    state: &mut NotifyReloadState,
    mut loader: F,
) -> NotifyReloadEvent
where
    F: FnMut() -> Result<NotifyConfig, String>,
{
    let fp = voice_config_files_fingerprint(config_path);
    if state.last_good_fp.as_ref() == Some(&fp) {
        return NotifyReloadEvent::Unchanged;
    }
    if state.last_bad_fp.as_ref() == Some(&fp) {
        return NotifyReloadEvent::SkippedFailed;
    }
    match loader() {
        Ok(cfg) => {
            state.last_good_fp = Some(fp);
            state.last_bad_fp = None;
            NotifyReloadEvent::Changed(cfg)
        }
        Err(e) => {
            state.last_bad_fp = Some(fp);
            NotifyReloadEvent::Failed(e)
        }
    }
}

// ---------------------------------------------------------------- outbox 投递

/// outbox payload → 通知 Message（图片/视频按当前磁盘状态读取）。
pub fn payload_to_message(payload: &Value) -> Message {
    let snapshot = payload["snapshot_path"].as_str().filter(|s| !s.is_empty());
    let image = snapshot.and_then(|p| fs::read(p).ok()).filter(|b| !b.is_empty());
    let mut video = payload["video_path"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    if let Some(v) = &video {
        if fs::metadata(v).map(|m| m.len() == 0).unwrap_or(true) {
            video = None;
        }
    }
    Message {
        text: payload["text"].as_str().unwrap_or("").to_string(),
        image_jpeg: image,
        video_path: video,
        owner: payload["name"].as_str().map(|s| s.to_string()),
        severity: payload["severity"].as_str().unwrap_or("event").to_string(),
        ts_ms: payload["ts_ms"].as_i64().unwrap_or(0),
    }
}

/// 处理一轮到期 outbox（due → 构建渠道 → send → mark_result），返回处理条数。
pub fn process_due_once(
    outbox: &Outbox,
    notify: &NotifyConfig,
    transport: Arc<dyn Transport>,
    logger: &Logger,
) -> Result<usize, String> {
    let mut total = 0usize;
    loop {
        let items = outbox.due(rw_core::now_ms(), 10)?;
        if items.is_empty() {
            break;
        }
        let n = items.len();
        let enabled_channels = effective_channels(notify);
        for item in &items {
            // 开关优先于一切发送与视频文件检查：已入队但渠道被禁用/events=false 的项安全跳过（不发 HTTP、不误报录像缺失）。
            let ch_norm = item.channel.trim().to_ascii_lowercase();
            if !enabled_channels.iter().any(|c| c == &ch_norm) || !channel_events_enabled(notify, &ch_norm) {
                let now = rw_core::now_ms();
                let reason = "channel disabled or events=false: skip unsent pending item";
                outbox.mark_skipped(item.id, now, reason)?;
                logger.info(&format!("outbox id={} channel={} skipped reason={}", item.id, item.channel, reason));
                total += 1;
                continue;
            }
            let payload = item.payload();
            if payload["kind"].as_str() == Some("video") {
                let now = rw_core::now_ms();
                let ready = payload["video_path"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from)
                    .map(|p| {
                        let mut rec_name = p.as_os_str().to_os_string();
                        rec_name.push(".recording");
                        let rec_marker = PathBuf::from(rec_name);
                        p.is_file()
                            && fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false)
                            && !rw_core::retention::is_recording_active(&rec_marker, now)
                            && rw_media::record::ready_marker_for(&p).is_file()
                    })
                    .unwrap_or(false);
                if !ready {
                    // 关联录像未正常收尾（缺 .ready）/已被清理或仍在录制：标记非 pending 终态，绝不外发半成品或降级纯文字。
                    let reason = "录像未正常收尾（缺 .ready）或已清理，跳过发送";
                    outbox.mark_result(item.id, &DeliveryResult::permanent(reason), now)?;
                    logger.info(&format!("outbox id={} {reason}", item.id));
                    total += 1;
                    continue;
                }
            }
            let msg = payload_to_message(&payload);
            let res = match build_channel(&item.channel, notify, transport.clone()) {
                Ok(ch) => ch.send(&msg),
                Err(e) => DeliveryResult::permanent(e),
            };
            let now = rw_core::now_ms();
            let status = outbox.mark_result(item.id, &res, now)?;
            if res.ok {
                logger.info(&format!("outbox id={} channel={} delivered", item.id, item.channel));
            } else {
                logger.warn(&format!(
                    "outbox id={} channel={} status={:?} attempts={} err={}",
                    item.id,
                    item.channel,
                    status,
                    item.attempts + 1,
                    rw_core::redact::redact_text_urls(&res.error)
                ));
            }
            total += 1;
        }
        if n < 10 {
            break;
        }
    }
    Ok(total)
}

fn spawn_outbox_worker(
    outbox: Outbox,
    notify_shared: SharedNotifyConfig,
    config_path: PathBuf,
    root: PathBuf,
    stop: Arc<AtomicBool>,
    logger: Logger,
) -> (JoinHandle<()>, Receiver<()>) {
    let (tx, rx) = mpsc::channel();
    let transport: Arc<dyn Transport> = Arc::new(UreqTransport::new());
    let handle = thread::spawn(move || {
        let mut current_cfg = notify_shared
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut reload_state = NotifyReloadState::default();
        let mut last_poll = Instant::now() - Duration::from_secs(2);
        while !stop.load(Ordering::Relaxed) {
            if last_poll.elapsed() >= Duration::from_millis(500) {
                last_poll = Instant::now();
                match poll_notify_config(&config_path, &mut reload_state, || {
                    load_config_with_root(&config_path, Some(&root)).map(|app| app.notify)
                }) {
                    NotifyReloadEvent::Changed(nc) => {
                        current_cfg = nc.clone();
                        *notify_shared.write().unwrap_or_else(|e| e.into_inner()) = nc;
                        logger.info("notify config hot-reloaded in outbox worker");
                    }
                    NotifyReloadEvent::Failed(e) => {
                        logger.warn(&format!("通知配置热重载失败，保留旧配置：{e}"));
                    }
                    NotifyReloadEvent::Unchanged | NotifyReloadEvent::SkippedFailed => {}
                }
            }
            // 每轮使用本地快照，HTTP 发送期间不持有任何锁；channels 为空时线程仍常驻等待热启用。
            if let Err(e) = process_due_once(&outbox, &current_cfg, transport.clone(), &logger) {
                logger.error(&format!("outbox worker: {e}"));
            }
            thread::sleep(Duration::from_millis(150));
        }
        let _ = tx.send(());
    });
    (handle, rx)
}

// ---------------------------------------------------------------- 检测/识别后端装配

trait PersonDetector: Send {
    fn detect(&mut self, frame: &Frame) -> Result<Vec<Detection>, String>;
}

impl PersonDetector for YoloDetector {
    fn detect(&mut self, frame: &Frame) -> Result<Vec<Detection>, String> {
        YoloDetector::detect(self, frame)
    }
}

struct NoPersonDetector;
impl PersonDetector for NoPersonDetector {
    fn detect(&mut self, _frame: &Frame) -> Result<Vec<Detection>, String> {
        Ok(Vec::new())
    }
}

/// 测试钩子（`RW_AGENT_TEST_FAKE=1`）：不加载 ORT 模型、不检测人、不识别脸。
struct NoFaceRecognizer;
impl FrameRecognizer for NoFaceRecognizer {
    fn analyze(&mut self, _frame: &Frame, _det: Option<&Detection>) -> Result<Option<crate::pipeline::FaceObservation>, String> {
        Ok(None)
    }
}

fn build_real_backends(settings: &AgentSettings) -> Result<(Box<dyn PersonDetector>, Box<dyn FrameRecognizer>), String> {
    let m = &settings.media;
    let env = rw_media::detector::init_environment()?;
    let det_path = PathBuf::from(&m.detector.onnx_model);
    let yolo = YoloDetector::load(
        env.clone(),
        &det_path,
        m.detector.imgsz,
        m.detector.conf,
        m.detector.iou,
        m.detector.threads,
    )?;
    let models_dir = Path::new(&settings.app.vision.models.det)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| settings.root.join("models"));
    let padding = settings
        .app
        .face
        .as_ref()
        .and_then(|f| f.get("padding"))
        .and_then(|v| v.as_i64())
        .unwrap_or(12);
    let rec = VisionRecognizer::load_with_env(env, settings.app.vision.clone(), &models_dir, padding)?;
    Ok((Box::new(yolo), Box::new(rec)))
}

fn is_finite_source(spec: &str) -> bool {
    let s = spec.trim();
    s.starts_with("images:") || s.starts_with("ffmpeg:")
}

fn sleep_with_stop(root: &Path, secs: f64) -> bool {
    let deadline = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
    loop {
        if stop_requested(root) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(100)));
    }
}

fn stop_and_log(
    recorder: &mut Recorder,
    reason: &str,
    logger: &Logger,
    last_error: &mut Option<String>,
) -> Option<rw_media::record::RecordOutcome> {
    match recorder.stop(reason) {
        Ok(o) => {
            logger.info(&format!(
                "record stop reason={} path={} encoder={} written={} dropped={} bytes={}",
                reason,
                o.path.display(),
                o.encoder,
                o.written,
                o.dropped,
                o.bytes
            ));
            Some(o)
        }
        Err(e) => {
            logger.warn(&format!("record stop 失败 reason={reason}: {e}"));
            *last_error = Some(format!("录像收尾失败: {e}"));
            None
        }
    }
}

/// 收尾成功后才入队视频通知；失败/未收尾文件由 sidecar 保持不可播。
fn stop_recording_and_notify(
    recorder: &mut Recorder,
    reason: &str,
    logger: &Logger,
    last_error: &mut Option<String>,
    pipeline: &mut Pipeline,
    notify_shared: &SharedNotifyConfig,
    video_ts_ms: i64,
) {
    if let Some(o) = stop_and_log(recorder, reason, logger, last_error) {
        let latest_notify = notify_shared.read().unwrap_or_else(|e| e.into_inner()).clone();
        pipeline.set_notify(latest_notify);
        match pipeline.enqueue_video_notice(&o.path, video_ts_ms) {
            Ok(Some(id)) => logger.info(&format!(
                "video notify enqueued outbox={} path={}",
                id,
                o.path.display()
            )),
            Ok(None) => {}
            Err(e) => logger.warn(&format!("视频通知入队失败 path={}: {e}", o.path.display())),
        }
    }
}

/// 录像看守计时（hold / max_seconds）：只在录像进行中才生效。
/// 未启动录像（本人只发照片、Ignored 静默、record.enabled=false）时 `stop_reason` 恒为 None，
/// 主循环直接回到空闲等待下一次触发，不进入 hold / max_seconds 收尾判定。
#[derive(Debug, Clone, Copy, Default)]
struct RecWatch {
    start_s: f64,
    last_activity_s: f64,
    video_ts_ms: i64,
}

impl RecWatch {
    /// 触发发生：仅当本次真的启动了录像才重置计时（已在录时沿用原录像起点）。
    fn on_trigger(&mut self, started: bool, now_s: f64, ts_ms: i64) {
        if started {
            self.start_s = now_s;
            self.last_activity_s = now_s;
            self.video_ts_ms = ts_ms;
        }
    }

    /// 检测到人形：录像进行中则顺延空闲计时。
    fn on_detection(&mut self, recording: bool, now_s: f64) {
        if recording {
            self.last_activity_s = now_s;
        }
    }

    /// 是否该收尾（`max_seconds` 优先于 `hold`）；未在录像 → None（不进入录像等待）。
    fn stop_reason(&self, recording: bool, now_s: f64, max_seconds: f64, hold_seconds: f64) -> Option<&'static str> {
        if !recording {
            return None;
        }
        let elapsed = now_s - self.start_s;
        let idle = now_s - self.last_activity_s;
        if elapsed >= max_seconds {
            Some("max_seconds")
        } else if idle >= hold_seconds {
            Some("hold")
        } else {
            None
        }
    }
}

/// 录像收尾看守 tick（与检测 gate / YOLO detect 结果解耦，主循环每帧必达处调用）。
fn tick_recording_stop_reason(
    rec: &RecWatch,
    recording: bool,
    now_s: f64,
    max_s: f64,
    hold_s: f64,
) -> Option<&'static str> {
    rec.stop_reason(recording, now_s, max_s, hold_s)
}

#[allow(clippy::too_many_arguments)]
fn mk_status(
    pid: u32,
    started_ms: i64,
    started_at: &str,
    source: &str,
    frames: u64,
    events_today: u64,
    last_event_at: &Option<String>,
    last_error: &Option<String>,
    dry_run: bool,
    recording: bool,
    state: &str,
    detail: Option<String>,
    now_ms: i64,
) -> StatusFile {
    StatusFile {
        pid,
        started_at: started_at.to_string(),
        started_ms,
        heartbeat_at: iso(now_ms),
        heartbeat_ms: now_ms,
        state: state.to_string(),
        source: rw_core::redact::redact_url(source),
        frames,
        events_today,
        last_event_at: last_event_at.clone(),
        last_error: last_error.as_deref().map(rw_core::redact::redact_text_urls),
        dry_run,
        recording,
        version: VERSION.to_string(),
        detail: detail.as_deref().map(rw_core::redact::redact_text_urls),
    }
}

// ---------------------------------------------------------------- watcher 主循环

#[derive(Debug, Clone)]
pub struct WatcherOptions {
    pub root: PathBuf,
    pub config_path: PathBuf,
    pub source: Option<String>,
    pub dry_run: bool,
    pub max_frames: Option<u64>,
}

fn fail_exit(root: &Path, logger: &Logger, started_ms: i64, reason: &str, code: i32, detail: String, frames: u64) -> ExitOutcome {
    let detail = rw_core::redact::redact_text_urls(&detail);
    let now = rw_core::now_ms();
    let at = iso(now);
    logger.error(&format!("agent failed reason={reason} code={code} detail={detail}"));
    let _ = write_last_exit(
        &last_exit_path(root),
        &LastExitFile {
            reason: reason.to_string(),
            at: at.clone(),
            at_ms: now,
            code,
            frames,
            detail: Some(detail.clone()),
        },
    );
    let st = StatusFile {
        pid: std::process::id(),
        started_at: at.clone(),
        started_ms,
        heartbeat_at: at,
        heartbeat_ms: now,
        state: "error".into(),
        source: String::new(),
        frames,
        events_today: 0,
        last_event_at: None,
        last_error: Some(detail.clone()),
        dry_run: false,
        recording: false,
        version: VERSION.to_string(),
        detail: Some(detail.clone()),
    };
    let _ = write_status(&status_path(root), &st);
    ExitOutcome { code, reason: reason.to_string(), detail: Some(detail) }
}

/// 前台运行 watcher 主循环，返回退出结果（同时已写 last_exit.json / status.json）。
pub fn run_watcher(opts: &WatcherOptions) -> ExitOutcome {
    let root = &opts.root;
    let _ = fs::create_dir_all(state_dir(root));
    let logs_dir = DataPaths::new(root).logs_dir();
    let _ = fs::create_dir_all(&logs_dir);
    let logger = Logger::new(logs_dir.join("agent.log"), LOG_MAX_BYTES);
    let started_ms = rw_core::now_ms();
    let started_at = iso(started_ms);
    let pid = std::process::id();

    // 防多开互斥：打开摄像头之前抢占 watch 命名互斥体（句柄保持到 run_watcher 返回）。
    // 冲突时不覆盖胜者的 status.json，只写 last_exit(reason=already_running, code=4) 并非 0 退出，
    // 由 guardian 按带退避 Restart 处理，等孤儿 watch 消亡后自动接管摄像头。
    let watch_mutex_name = role_mutex_name("watch", root);
    let _watch_mutex = acquire_named_mutex(&watch_mutex_name);
    if !_watch_mutex.acquired() {
        let now = rw_core::now_ms();
        let msg = format!("已有其他 watch 持有互斥体 {watch_mutex_name}，不打开摄像头并退出");
        logger.warn(&format!("agent already_running code=4 detail={msg}"));
        let _ = write_last_exit(
            &last_exit_path(root),
            &LastExitFile {
                reason: "already_running".to_string(),
                at: iso(now),
                at_ms: now,
                code: 4,
                frames: 0,
                detail: Some(msg.clone()),
            },
        );
        return ExitOutcome { code: 4, reason: "already_running".to_string(), detail: Some(msg) };
    }

    // 测试钩子：立即异常退出（验证 guardian 重启与退避）
    if std::env::var("RW_AGENT_TEST_CRASH").ok().as_deref() == Some("1") {
        return fail_exit(root, &logger, started_ms, "camera_error", 3, "test_crash".into(), 0);
    }

    let settings = match load_agent_settings(root, &opts.config_path, opts.source.clone(), opts.dry_run, opts.max_frames) {
        Ok(s) => s,
        Err(e) => return fail_exit(root, &logger, started_ms, "config_error", 1, e, 0),
    };
    logger.info(&format!(
        "agent start pid={} version={} root={} source={} dry_run={} max_frames={:?}",
        pid, VERSION, root.display(), rw_core::redact::redact_url(&settings.source), settings.dry_run, settings.max_frames
    ));

    let fake = std::env::var("RW_AGENT_TEST_FAKE").ok().as_deref() == Some("1");
    let (mut detector, recognizer): (Box<dyn PersonDetector>, Box<dyn FrameRecognizer>) = if fake {
        logger.warn("RW_AGENT_TEST_FAKE=1：跳过 ORT 模型加载（仅测试钩子）");
        (Box::new(NoPersonDetector), Box::new(NoFaceRecognizer))
    } else {
        match build_real_backends(&settings) {
            Ok(pair) => pair,
            Err(e) => return fail_exit(root, &logger, started_ms, "config_error", 1, e, 0),
        }
    };

    let mut pipeline = match Pipeline::open(root, &settings.app, settings.dry_run, recognizer) {
        Ok(p) => p,
        Err(e) => return fail_exit(root, &logger, started_ms, "config_error", 1, e, 0),
    };

    // 语音播报（worker 仅 voice.enabled 时启动；失败只记日志/last_error，不影响主流程）
    let voice_cfg = settings.voice.clone();
    let voice = rw_aux::voice::Voice::new(voice_cfg.clone());
    if voice_cfg.enabled {
        logger.info(&format!(
            "voice enabled text={:?} require_face={} cooldown_seconds={} volume_mode={}",
            voice_cfg.text, voice_cfg.require_face, voice_cfg.cooldown_seconds, voice_cfg.effective_volume_mode()
        ));
    }

    // outbox worker（dry-run 不启动发送线程）
    let worker_stop = Arc::new(AtomicBool::new(false));
    let notify_shared: SharedNotifyConfig = Arc::new(std::sync::RwLock::new(settings.app.notify.clone()));
    let worker = if !settings.dry_run {
        let h = spawn_outbox_worker(
            pipeline.outbox().clone(),
            notify_shared.clone(),
            settings.config_path.clone(),
            root.to_path_buf(),
            worker_stop.clone(),
            logger.clone(),
        );
        logger.info("outbox worker started");
        Some(h)
    } else {
        None
    };

    // B3a：后台自动清理（dry-run 不启动；15s 初始延迟避免影响短时测试/启动期产物；RAII guard 随会话退出停线程）
    let _storage_cleanup_guard = if !settings.dry_run {
        Some(crate::retention_runner::spawn_storage_cleanup(
            root, &settings.config_path, crate::retention_runner::DEFAULT_INITIAL_DELAY, None,
        ))
    } else {
        None
    };

    let mut gate = MotionGate::new(settings.media.gate.clone());
    let mut tracker = TriggerTracker::new(settings.media.detector.trigger_frames);
    let mut recorder = Recorder::new(settings.media.record.clone());
    let read_timeout = Duration::from_millis(settings.media.camera.read_timeout_ms.max(50));
    let test_delay_ms: Option<u64> = std::env::var("RW_AGENT_TEST_FRAME_DELAY_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());

    let mut frames: u64 = 0;
    let mut events_today: u64 = 0;
    let mut today_date = LocalStamp::now().date;
    let mut last_event_at: Option<String> = None;
    let mut last_error: Option<String> = None;
    let mut last_detection_at: Option<f64> = None;
    let mut last_trigger_s: Option<f64> = None;
    let mut rec = RecWatch::default();
    let mut backoff = settings.reconnect_seconds;
    let loop_start = Instant::now();
    let mut last_status_write: Option<Instant> = None;
    let mut last_status_write_err_log: Option<Instant> = None;
    let mut last_rec_touch = Instant::now();
    let mut voice_reload = VoiceReloadState::default();
    let finite = is_finite_source(&settings.source);

    #[allow(unused_assignments)]
    let mut exit = ExitOutcome { code: 0, reason: "graceful".into(), detail: None };

    'outer: loop {
        if stop_requested(root) {
            exit = ExitOutcome { code: 0, reason: "graceful".into(), detail: Some("stop_request".into()) };
            break 'outer;
        }
        if let Some(mf) = settings.max_frames {
            if frames >= mf {
                exit = ExitOutcome { code: 0, reason: "graceful".into(), detail: Some("max_frames".into()) };
                break 'outer;
            }
        }

        // 打开采集源（设备类失败按退避重连；配置/索引错误直接 camera_error）
        let mut source: Box<dyn FrameSource> = 'open: loop {
            if stop_requested(root) {
                exit = ExitOutcome { code: 0, reason: "graceful".into(), detail: Some("stop_request".into()) };
                break 'outer;
            }
            match open_source(&settings.source, &settings.media) {
                Ok(mut s) => match s.open() {
                    Ok(()) => {
                        logger.info(&capture_opened_log_line(&settings.source));
                        backoff = settings.reconnect_seconds;
                        break 'open s;
                    }
                    Err(e) => {
                        let msg = format!("打开采集源失败: {e}");
                        last_error = Some(msg.clone());
                        logger.warn(&msg);
                        if finite {
                            exit = ExitOutcome { code: 2, reason: "source_error".into(), detail: Some(msg) };
                            break 'outer;
                        }
                        if !sleep_with_stop(root, backoff) {
                            exit = ExitOutcome { code: 0, reason: "graceful".into(), detail: Some("stop_request".into()) };
                            break 'outer;
                        }
                        backoff = (backoff * 2.0).min(settings.reconnect_max_seconds).max(0.05);
                        gate.reset();
                        tracker.reset();
                        last_detection_at = None;
                        continue 'open;
                    }
                },
                Err(e) => {
                    let msg = format!("采集源初始化失败: {e}");
                    last_error = Some(msg.clone());
                    if finite {
                        exit = ExitOutcome { code: 2, reason: "source_error".into(), detail: Some(msg) };
                    } else {
                        exit = ExitOutcome { code: 3, reason: "camera_error".into(), detail: Some(msg) };
                    }
                    break 'outer;
                }
            }
        };

        'session: loop {
            if stop_requested(root) {
                exit = ExitOutcome { code: 0, reason: "graceful".into(), detail: Some("stop_request".into()) };
                break 'outer;
            }
            if let Some(mf) = settings.max_frames {
                if frames >= mf {
                    exit = ExitOutcome { code: 0, reason: "graceful".into(), detail: Some("max_frames".into()) };
                    break 'outer;
                }
            }
            // 录像期间每 ≥5 秒刷新外层 .recording 心跳（无新帧循环也覆盖；observe 内部另有独立 5s touch）
            if recorder.recording() && last_rec_touch.elapsed() >= Duration::from_secs(5) {
                last_rec_touch = Instant::now();
                if let Err(e) = recorder.touch_recording_marker() {
                    logger.warn(&format!("录像活跃标记刷新失败（不中断录像）: {e}"));
                }
            }
            match source.next_frame(read_timeout) {
                Ok(Some(frame)) => {
                    frames += 1;
                    let now_s = loop_start.elapsed().as_secs_f64();
                    let date_now = LocalStamp::now().date;
                    if date_now != today_date {
                        today_date = date_now;
                        events_today = 0;
                    }
                    recorder.observe(&frame, frame.ts_ms);
                    let busy = is_busy(
                        recorder.recording(),
                        last_detection_at,
                        now_s,
                        settings.media.gate.idle_grace_seconds,
                    );
                    if gate.should_infer(&frame, now_s, busy) {
                        match detector.detect(&frame) {
                            Ok(dets) => {
                                let has_person = !dets.is_empty();
                                if has_person {
                                    last_detection_at = Some(now_s);
                                    rec.on_detection(recorder.recording(), now_s);
                                }
                                let entered = tracker.observe(has_person);
                                if should_emit_trigger(entered, last_trigger_s, now_s, settings.cooldown_seconds) {
                                    tracker.reset();
                                    last_trigger_s = Some(now_s);
                                    let ts_ms = rw_core::now_ms();
                                    let input = TriggerInput {
                                        ts_ms,
                                        frame: frame.clone(),
                                        detections: dets,
                                        stamp: LocalStamp::now(),
                                    };
                                    {
                                        let latest_notify = notify_shared.read().unwrap_or_else(|e| e.into_inner()).clone();
                                        pipeline.set_notify(latest_notify);
                                    }
                                    match pipeline.handle_trigger(input, Some(&mut recorder as &mut dyn TriggerRecorder)) {
                                        Ok(o) => {
                                            // 只有真的启动了录像才进入 hold / max_seconds 看守计时；
                                            // 本人（只发照片）与 Ignored 不录像，直接回到空闲等待。
                                            rec.on_trigger(o.video_started, now_s, ts_ms);
                                            events_today += 1;
                                            last_event_at = Some(iso(ts_ms));
                                            if let Some(e) = &o.recognition_error {
                                                last_error = Some(format!("人脸识别失败: {e}"));
                                                logger.warn(&last_error.clone().unwrap());
                                            }
                                            if let Some(e) = &o.video_error {
                                                last_error = Some(format!("录像启动失败: {e}"));
                                                logger.warn(&last_error.clone().unwrap());
                                            }
                                            if let Some(e) = &o.template_error {
                                                last_error = Some(format!("模板库热重载失败: {e}"));
                                                logger.warn(&last_error.clone().unwrap());
                                            }
                                            let current_voice_cfg = voice.config_snapshot();
                                            if rw_aux::voice::should_speak_alert(&current_voice_cfg, &o.kind, o.face_detected) {
                                                let voice_name = pipeline.voice_identity_name(&o);
                                                let decision = rw_aux::voice::resolve_voice_decision(
                                                    &current_voice_cfg,
                                                    &rw_aux::voice::VoiceIdentity {
                                                        kind: &o.kind,
                                                        name: voice_name.as_deref(),
                                                        cluster_id: o.cluster_id,
                                                        hits: o.hits as u64,
                                                    },
                                                );
                                                match if decision.enabled && !decision.text.is_empty() {
                                                    voice.speak_with(&decision.text, &decision.dedup_key, Some(decision.cooldown_seconds))
                                                } else {
                                                    rw_aux::voice::SpeakOutcome::Disabled
                                                } {
                                                    rw_aux::voice::SpeakOutcome::Queued => {
                                                        logger.info(&format!(
                                                            "voice queued kind={} face={} text={:?}",
                                                            o.kind, o.face_detected, decision.text
                                                        ));
                                                    }
                                                    rw_aux::voice::SpeakOutcome::Cooldown => {
                                                        logger.info("voice skipped reason=cooldown");
                                                    }
                                                    rw_aux::voice::SpeakOutcome::QueueFull => {
                                                        logger.warn("voice dropped reason=queue_full");
                                                    }
                                                    other => {
                                                        logger.warn(&format!("voice skipped reason={other:?}"));
                                                    }
                                                }
                                                if let Some(e) = voice.last_error() {
                                                    last_error = Some(format!("语音播报失败: {e}"));
                                                    logger.warn(&last_error.clone().unwrap());
                                                }
                                            }
                                            logger.info(&format!(
                                                "event id={} kind={} label={} hits={} prompt={} jpg={} outbox={} dry_run={} text={:?}",
                                                o.event_id,
                                                o.kind,
                                                o.label,
                                                o.hits,
                                                o.prompt,
                                                o.jpg_path.display(),
                                                o.enqueued.len(),
                                                o.dry_run,
                                                o.text
                                            ));
                                        }
                                        Err(e) => {
                                            last_error = Some(format!("事件处理失败: {e}"));
                                            logger.error(&last_error.clone().unwrap());
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                last_error = Some(format!("人形检测失败: {e}"));
                                logger.error(&last_error.clone().unwrap());
                            }
                        }
                    }
                    // 录像 stop_reason 看守移出 gate.should_infer / detect Ok 分支：gate 拦截或持续 Err 也每帧检查
                    if let Some(reason) = tick_recording_stop_reason(
                        &rec,
                        recorder.recording(),
                        now_s,
                        settings.media.record.max_seconds,
                        settings.hold_seconds,
                    ) {
                        stop_recording_and_notify(
                            &mut recorder,
                            reason,
                            &logger,
                            &mut last_error,
                            &mut pipeline,
                            &notify_shared,
                            rec.video_ts_ms,
                        );
                    }
                    let due_status = last_status_write
                        .map(|t| t.elapsed() >= Duration::from_millis(STATUS_INTERVAL_MS))
                        .unwrap_or(true);
                    if due_status {
                        match poll_voice_config(&settings.config_path, &mut voice_reload, || {
                            let app = rw_core::load_config_with_root(&settings.config_path, Some(root))?;
                            Ok(rw_aux::voice::VoiceConfig::from_app_config(&app))
                        }) {
                            VoiceReloadEvent::Changed(new_cfg) => {
                                voice.update_config(new_cfg);
                                logger.info("voice config hot-reloaded from config files");
                            }
                            VoiceReloadEvent::Failed(e) => {
                                logger.warn(&format!("语音配置热重载失败，保留旧配置：{e}"));
                            }
                            VoiceReloadEvent::Unchanged | VoiceReloadEvent::SkippedFailed => {}
                        }
                        let now = rw_core::now_ms();
                        let st = mk_status(
                            pid,
                            started_ms,
                            &started_at,
                            &settings.source,
                            frames,
                            events_today,
                            &last_event_at,
                            &last_error,
                            settings.dry_run,
                            recorder.recording(),
                            "running",
                            None,
                            now,
                        );
                        if let Err(e) = write_status(&status_path(root), &st) {
                            if last_status_write_err_log
                                .map(|t| t.elapsed() >= Duration::from_secs(30))
                                .unwrap_or(true)
                            {
                                logger.warn(&format!("status.json 写入失败（可能导致心跳过期误判，不影响写入频率）: {e}"));
                                last_status_write_err_log = Some(Instant::now());
                            }
                        }
                        last_status_write = Some(Instant::now());
                    }
                    if let Some(ms) = test_delay_ms {
                        if ms > 0 {
                            thread::sleep(Duration::from_millis(ms));
                        }
                    }
                }
                Ok(None) => {
                    if finite {
                        let detail = if settings.max_frames.map(|m| frames >= m).unwrap_or(false) {
                            "max_frames"
                        } else {
                            "source_end"
                        };
                        exit = ExitOutcome { code: 0, reason: "graceful".into(), detail: Some(detail.into()) };
                        break 'outer;
                    }
                    let msg = "采集源超时/读到结尾，准备重连".to_string();
                    last_error = Some(msg.clone());
                    logger.warn(&msg);
                    if recorder.recording() {
                        stop_recording_and_notify(
                            &mut recorder,
                            "reconnect",
                            &logger,
                            &mut last_error,
                            &mut pipeline,
                            &notify_shared,
                            rec.video_ts_ms,
                        );
                    }
                    gate.reset();
                    tracker.reset();
                    last_detection_at = None;
                    source.close();
                    if !sleep_with_stop(root, backoff) {
                        exit = ExitOutcome { code: 0, reason: "graceful".into(), detail: Some("stop_request".into()) };
                        break 'outer;
                    }
                    backoff = (backoff * 2.0).min(settings.reconnect_max_seconds).max(0.05);
                    break 'session;
                }
                Err(e) => {
                    let msg = format!("读帧失败: {e}");
                    last_error = Some(msg.clone());
                    logger.warn(&msg);
                    if finite {
                        exit = ExitOutcome { code: 2, reason: "source_error".into(), detail: Some(msg) };
                        break 'outer;
                    }
                    if recorder.recording() {
                        stop_recording_and_notify(
                            &mut recorder,
                            "reconnect",
                            &logger,
                            &mut last_error,
                            &mut pipeline,
                            &notify_shared,
                            rec.video_ts_ms,
                        );
                    }
                    gate.reset();
                    tracker.reset();
                    last_detection_at = None;
                    source.close();
                    if !sleep_with_stop(root, backoff) {
                        exit = ExitOutcome { code: 0, reason: "graceful".into(), detail: Some("stop_request".into()) };
                        break 'outer;
                    }
                    backoff = (backoff * 2.0).min(settings.reconnect_max_seconds).max(0.05);
                    break 'session;
                }
            }
        }
    }

    // —— 收尾 ——
    if recorder.recording() {
        stop_recording_and_notify(
            &mut recorder,
            "exit",
            &logger,
            &mut last_error,
            &mut pipeline,
            &notify_shared,
            rec.video_ts_ms,
        );
    }
    recorder.shutdown();
    if !voice.shutdown(Duration::from_millis(800)) {
        logger.warn("voice worker 未在 800ms 内收尾，放弃等待");
    }
    if let Some(e) = voice.last_error() {
        last_error = Some(format!("语音播报失败: {e}"));
        logger.warn(&last_error.clone().unwrap());
    }
    if let Some((handle, rx)) = worker {
        worker_stop.store(true, Ordering::Relaxed);
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(()) => {
                let _ = handle.join();
                logger.info("outbox worker stopped");
            }
            Err(_) => logger.warn("outbox worker 未在 2 秒内退出，放弃等待"),
        }
    }
    let now = rw_core::now_ms();
    let state_str = if exit.code == 0 { "stopped" } else { "error" };
    let st = mk_status(
        pid,
        started_ms,
        &started_at,
        &settings.source,
        frames,
        events_today,
        &last_event_at,
        &last_error,
        settings.dry_run,
        false,
        state_str,
        exit.detail.clone(),
        now,
    );
    let _ = write_status(&status_path(root), &st);
    let _ = write_last_exit(
        &last_exit_path(root),
        &LastExitFile {
            reason: exit.reason.clone(),
            at: iso(now),
            at_ms: now,
            code: exit.code,
            frames,
            detail: exit.detail.clone(),
        },
    );
    if exit.reason == "graceful" && exit.detail.as_deref() == Some("stop_request") {
        consume_stop_request(root);
    }
    logger.info(&format!(
        "agent exit reason={} code={} frames={} detail={:?}",
        exit.reason, exit.code, frames, exit.detail
    ));
    exit
}

// ---------------------------------------------------------------- 单测

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::test_support::temp_root;

    #[test]
    fn t3s_logger_write_redacts_rtsp_and_query_secrets() {
        let root = temp_root("t3s_logger_redact");
        fs::create_dir_all(&root).unwrap();
        let log_path = root.join("agent.log");
        let logger = Logger::new(log_path.clone(), 1024 * 1024);
        logger.info("open failed rtsp://user:Passw0rd!@host/x?token=secret_q end");
        let content = fs::read_to_string(&log_path).unwrap();
        assert!(!content.contains("Passw0rd!") && !content.contains("secret_q"), "{content}");
        assert!(content.contains("rtsp://user:***@host") && content.contains("token=***"), "{content}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn t3s_mk_status_serializes_redacted_source() {
        let now = 1_800_000_000_000i64;
        let st = mk_status(
            123, now - 1000, &iso(now - 1000),
            "rtsp://alice:StatusPass77@10.0.0.1:554/live?token=StatusTok66&profile=hd",
            1, 0, &None, &None, true, false, "running", None, now,
        );
        let json = serde_json::to_string(&st).unwrap();
        assert!(!json.contains("StatusPass77") && !json.contains("StatusTok66"), "{json}");
        assert!(st.source.contains("rtsp://alice:***@10.0.0.1:554") && st.source.contains("profile=hd"), "{}", st.source);
    }

    #[test]
    fn t3s_redact_source_text_overlay_does_not_double_mask() {
        let once = rw_media::capture::redact_source_text("rtsp://u:topsecret@10.0.0.1:554/Streaming?token=tok123&profile=hd");
        let twice = rw_core::redact::redact_text(&once, &AppConfig::default());
        assert!(!twice.contains("topsecret") && !twice.contains("tok123"), "{twice}");
        assert_eq!(twice.matches("***").count(), 2, "{twice}");
        assert!(twice.contains("rtsp://u:***@10.0.0.1:554/Streaming?") && twice.contains("profile=hd"), "{twice}");
    }

    #[test]
    fn t3s_fix1_mk_status_and_write_status_sanitize_error_fields() {
        let root = temp_root("t3s_fix1_status_write");
        fs::create_dir_all(&root).unwrap();
        let now = 1_800_000_000_000i64;
        let err = "pull failed rtsp://token-only@127.0.0.1:554/ch?token=secret_q and rtsp://user:pw@h/x?token=secret_q";
        let st = mk_status(7, now, &iso(now), "rtsp://u:pw@h/x", 0, 0, &None, &Some(err.into()), true, false, "error", Some(err.into()), now);
        let p1 = root.join("mk_status.json");
        write_status(&p1, &st).unwrap();
        let f1 = fs::read_to_string(&p1).unwrap();
        assert!(!f1.contains("token-only") && !f1.contains("secret_q"), "mk_status file leaked: {f1}");
        assert!(!st.last_error.as_deref().unwrap_or("").contains("token-only") && st.detail.as_deref().unwrap_or("").contains("***"), "{st:?}");

        // 直接绕过构造点调用统一 write_status 出口，也必须兜底净化
        let raw = StatusFile { source: "rtsp://token-only@127.0.0.1:554/ch?token=secret_q".into(), last_error: Some(err.into()), detail: Some(err.into()), ..Default::default() };
        let p2 = root.join("raw_status.json");
        write_status(&p2, &raw).unwrap();
        let f2 = fs::read_to_string(&p2).unwrap();
        assert!(!f2.contains("token-only") && !f2.contains("secret_q"), "write_status fallback leaked: {f2}");
        let raw_ex = LastExitFile { detail: Some(err.into()), ..Default::default() };
        let p3 = root.join("raw_last_exit.json");
        write_last_exit(&p3, &raw_ex).unwrap();
        let f3 = fs::read_to_string(&p3).unwrap();
        assert!(!f3.contains("token-only") && !f3.contains("secret_q"), "write_last_exit fallback leaked: {f3}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn t3s_fix1_fail_exit_sanitizes_status_and_last_exit_files() {
        let root = temp_root("t3s_fix1_fail_exit");
        fs::create_dir_all(&root).unwrap();
        let logger = Logger::new(root.join("agent.log"), 1024 * 1024);
        let detail = "open rtsp://token-only@127.0.0.1:554/ch?token=secret_q failed; rtsp://user:pw@h/x?token=secret_q".to_string();
        let out = fail_exit(&root, &logger, 1_800_000_000_000, "camera_error", 2, detail, 3);
        let st_json = fs::read_to_string(status_path(&root)).unwrap();
        let ex_json = fs::read_to_string(last_exit_path(&root)).unwrap();
        let log_txt = fs::read_to_string(root.join("agent.log")).unwrap();
        for (label, text) in [("status", &st_json), ("last_exit", &ex_json), ("log", &log_txt)] {
            assert!(!text.contains("token-only") && !text.contains("secret_q"), "{label} leaked: {text}");
        }
        assert!(!out.detail.unwrap_or_default().contains("token-only"), "ExitOutcome detail leaked");
        assert!(st_json.contains("***"), "expected masks in status.json: {st_json}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn voice_config_hot_reload_fingerprint_bad_yaml_and_retry() {
        use rw_aux::voice::VoiceConfig;
        use std::cell::Cell;
        let dir = temp_root("voice_hot_reload");
        fs::create_dir_all(&dir).unwrap();
        let main = dir.join("config.yaml");
        let local = dir.join("config.local.yaml");
        fs::write(&main, "voice:\n  enabled: false\n  text: 初始文案\n").unwrap();
        let mut state = VoiceReloadState::default();
        let calls = Cell::new(0usize);
        let mut loader = || {
            calls.set(calls.get() + 1);
            let app = rw_core::load_config_with_root(&main, Some(&dir))?;
            Ok(VoiceConfig::from_app_config(&app))
        };
        match poll_voice_config(&main, &mut state, &mut loader) {
            VoiceReloadEvent::Changed(c) => {
                assert!(!c.enabled);
                assert_eq!(c.text, "初始文案");
            }
            other => panic!("首次应加载: {:?}", std::mem::discriminant(&other)),
        }
        assert!(matches!(poll_voice_config(&main, &mut state, &mut loader), VoiceReloadEvent::Unchanged));
        assert_eq!(calls.get(), 1, "同指纹不重复加载");

        fs::write(&local, "voice:\n  enabled: true\n  text: 新文案一二\n").unwrap();
        match poll_voice_config(&main, &mut state, &mut loader) {
            VoiceReloadEvent::Changed(c) => {
                assert!(c.enabled);
                assert_eq!(c.text, "新文案一二");
            }
            _ => panic!("local 修改后应重载"),
        }

        fs::write(&local, "voice:\n  enabled: [unclosed\n").unwrap();
        match poll_voice_config(&main, &mut state, &mut loader) {
            VoiceReloadEvent::Failed(e) => assert!(!e.is_empty()),
            _ => panic!("坏 YAML 应返回 Failed"),
        }
        assert!(matches!(poll_voice_config(&main, &mut state, &mut loader), VoiceReloadEvent::SkippedFailed));
        assert_eq!(calls.get(), 3, "首次 + local 变更 + 坏文件各一次；坏指纹第二次不重试");
        fs::write(&local, "voice:\n  enabled: false\n  text: 修复后文案\n").unwrap();
        match poll_voice_config(&main, &mut state, &mut loader) {
            VoiceReloadEvent::Changed(c) => assert_eq!(c.text, "修复后文案"),
            _ => panic!("修复后应重载成功"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watchdog_tick_stops_recording_under_continuous_detect_errors() {
        // 模拟主循环 0..350s：gate 不放行 / detect 持续 Err（从不调用 on_detection、不进 detect Ok）
        let mut rec = RecWatch::default();
        rec.on_trigger(true, 0.0, 999_000);
        let recording = true;
        let mut stop_at: Option<f64> = None;
        for step in 0..=350 {
            let now_s = step as f64;
            if let Some(reason) = tick_recording_stop_reason(&rec, recording, now_s, 300.0, 1000.0) {
                assert_eq!(reason, "max_seconds");
                assert_eq!(reason, rec.stop_reason(recording, now_s, 300.0, 1000.0).unwrap());
                stop_at = Some(now_s);
                break;
            }
            assert!(now_s < 300.0, "未到 max_seconds 不得误停: now_s={now_s}");
        }
        assert_eq!(stop_at, Some(300.0), "连续 detect Err 下超过 max_seconds 必产生停止原因");
        assert_eq!(tick_recording_stop_reason(&rec, false, 500.0, 300.0, 1000.0), None, "已停止后不再触发");

        // hold 空闲看守同样不依赖 detect Ok：20s hold 在无任何检出回调时也会触发
        let mut rec2 = RecWatch::default();
        rec2.on_trigger(true, 0.0, 1);
        assert_eq!(tick_recording_stop_reason(&rec2, true, 19.9, 300.0, 20.0), None);
        assert_eq!(tick_recording_stop_reason(&rec2, true, 20.0, 300.0, 20.0), Some("hold"));
    }

    #[test]
    fn rec_watch_does_not_enter_hold_when_recording_not_started() {
        // 本人 / Ignored / record.enabled=false：handle_trigger 返回 video_started=false
        let mut rec = RecWatch::default();
        rec.on_trigger(false, 10.0, 1_000);
        assert_eq!(rec.video_ts_ms, 0, "未启动录像不该记录录像时间戳");
        assert_eq!(rec.start_s, 0.0, "未启动录像不该进入看守计时");
        // 远超 hold(20s)/max_seconds 也不会触发收尾 → 主循环直接回到空闲等待
        assert_eq!(rec.stop_reason(false, 500.0, 300.0, 20.0), None, "未录像不得进入 hold / max_seconds 收尾");
    }

    #[test]
    fn rec_watch_hold_and_max_seconds_state_machine() {
        let mut rec = RecWatch::default();
        rec.on_trigger(true, 10.0, 1_000);
        assert_eq!(rec.video_ts_ms, 1_000);
        assert_eq!(rec.stop_reason(true, 10.5, 300.0, 20.0), None, "刚启动不收尾");
        // 人在场持续检测 → 顺延空闲计时
        rec.on_detection(true, 25.0);
        assert_eq!(rec.stop_reason(true, 29.0, 300.0, 20.0), None, "空闲 4s < hold 20s");
        assert_eq!(rec.stop_reason(true, 45.0, 300.0, 20.0), Some("hold"));
        // 未录像时 on_detection 不改计时
        let mut rec2 = RecWatch::default();
        rec2.on_trigger(true, 10.0, 2_000);
        rec2.on_detection(false, 20.0);
        assert_eq!(rec2.stop_reason(true, 25.0, 300.0, 20.0), None, "未录像时的人形检测不顺延空闲计时（空闲从触发时刻算）");
        assert_eq!(rec2.stop_reason(true, 31.0, 300.0, 20.0), Some("hold"), "空闲 21s ≥ hold 20s");
        // max_seconds 优先于 hold
        let mut rec3 = RecWatch::default();
        rec3.on_trigger(true, 0.0, 3_000);
        rec3.on_detection(true, 301.0);
        assert_eq!(rec3.stop_reason(true, 301.0, 300.0, 20.0), Some("max_seconds"));
        // 已在录时的再次触发（started=false）不重置录像起点/时间戳
        let mut rec4 = RecWatch::default();
        rec4.on_trigger(true, 10.0, 4_000);
        rec4.on_trigger(false, 40.0, 5_000);
        assert_eq!(rec4.start_s, 10.0, "进行中的录像不因再次触发而被延长");
        assert_eq!(rec4.video_ts_ms, 4_000);
        assert_eq!(rec4.stop_reason(true, 311.0, 300.0, 20.0), Some("max_seconds"));
    }

    #[test]
    fn trigger_identity_decides_whether_watcher_watches_recording() {
        use crate::pipeline::test_support::*;
        // 本人触发 → 不录像 → watcher 不进入 hold 等待
        let root = temp_root("watch_owner");
        let mut store = rw_vision::TemplateStore::new();
        let e_owner = basis(0);
        store.add("owner", rw_vision::PersonKind::Owner, e_owner.clone(), "base");
        let mut p_parts = parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_owner)]));
        p_parts.template_store = store;
        let mut p = Pipeline::with_parts(p_parts);
        let mut fake = FakeRecorder::new();
        let out = p.handle_trigger(input(1_000), Some(&mut fake)).unwrap();
        assert_eq!(out.kind, "owner_enter");
        assert!(fake.starts.is_empty(), "本人不应启动录像");
        let mut rec = RecWatch::default();
        rec.on_trigger(out.video_started, 10.0, 1_000);
        assert_eq!(rec.stop_reason(fake.recording(), 60.0, 300.0, 20.0), None, "本人触发后不进入 hold 等待");

        // 陌生人触发 → 录像 → watcher 进入 hold 判定
        let root2 = temp_root("watch_stranger");
        let mut p2 = Pipeline::with_parts(parts(&root2, false, "alert", FakeRecognizer::new(vec![face(basis(5))])));
        let mut fake2 = FakeRecorder::new();
        let out2 = p2.handle_trigger(input(2_000), Some(&mut fake2)).unwrap();
        assert_eq!(out2.kind, "stranger_enter");
        assert_eq!(fake2.starts.len(), 1);
        let mut rec2 = RecWatch::default();
        rec2.on_trigger(out2.video_started, 10.0, 2_000);
        assert_eq!(rec2.stop_reason(fake2.recording(), 60.0, 300.0, 20.0), Some("hold"), "陌生人触发后应进入 hold 收尾");
    }

    #[test]
    fn status_file_roundtrip_and_heartbeat_freshness() {
        let root = temp_root("state");
        let now = 1_800_000_000_000i64;
        let st = mk_status(
            4321,
            now - 5_000,
            &iso(now - 5_000),
            "images:D:/frames",
            10,
            2,
            &Some(iso(now - 1_000)),
            &None,
            true,
            false,
            "running",
            None,
            now,
        );
        write_status(&status_path(&root), &st).unwrap();
        let back = read_status(&status_path(&root)).unwrap();
        assert_eq!(back.pid, 4321);
        assert_eq!(back.state, "running");
        assert_eq!(back.frames, 10);
        assert_eq!(back.events_today, 2);
        assert_eq!(back.heartbeat_ms, now);
        // 心跳新鲜判定
        assert!(is_heartbeat_fresh(now + 1_000, now, 120));
        assert!(is_heartbeat_fresh(now + 120_000, now, 120), "正好到阈值仍算新鲜");
        assert!(!is_heartbeat_fresh(now + 120_001, now, 120), "超过阈值判离线");
        assert!(!is_heartbeat_fresh(now, 0, 120), "无心跳判离线");
    }

    #[test]
    fn stop_request_and_paused_markers() {
        let root = temp_root("markers");
        assert!(!stop_requested(&root));
        assert!(!is_paused(&root));
        let m = request_stop(&root).unwrap();
        assert!(stop_requested(&root));
        assert!(m.at_ms > 0);
        // watcher 消费后删除
        consume_stop_request(&root);
        assert!(!stop_requested(&root));
        // paused 标记
        set_paused(&root).unwrap();
        assert!(is_paused(&root));
        assert!(paused_marker(&root).is_some());
        clear_paused(&root);
        assert!(!is_paused(&root));
    }

    #[test]
    fn last_exit_roundtrip() {
        let root = temp_root("exit");
        let ex = LastExitFile {
            reason: "graceful".into(),
            at: iso(1_800_000_000_000),
            at_ms: 1_800_000_000_000,
            code: 0,
            frames: 10,
            detail: Some("max_frames".into()),
        };
        write_last_exit(&last_exit_path(&root), &ex).unwrap();
        let back = read_last_exit(&last_exit_path(&root)).unwrap();
        assert_eq!(back.reason, "graceful");
        assert_eq!(back.code, 0);
        assert_eq!(back.frames, 10);
        assert_eq!(back.detail.as_deref(), Some("max_frames"));
    }

    #[test]
    fn payload_to_message_reads_snapshot_and_existing_video() {
        let root = temp_root("payload");
        let jpg = root.join("a.jpg");
        let mp4 = root.join("a.mp4");
        fs::write(&jpg, b"\xff\xd8fakejpeg").unwrap();
        fs::write(&mp4, b"fakevideo").unwrap();
        let payload = serde_json::json!({
            "text": "张三进入房间",
            "severity": "event",
            "ts_ms": 123,
            "name": "张三",
            "snapshot_path": jpg.to_string_lossy(),
            "video_path": mp4.to_string_lossy(),
        });
        let msg = payload_to_message(&payload);
        assert_eq!(msg.text, "张三进入房间");
        assert_eq!(msg.owner.as_deref(), Some("张三"));
        assert_eq!(msg.ts_ms, 123);
        assert_eq!(msg.image_jpeg.as_deref(), Some(&b"\xff\xd8fakejpeg"[..]));
        assert_eq!(msg.video_path.as_deref(), Some(mp4.as_path()));
        // 缺失文件不报错，字段为 None
        let p2 = serde_json::json!({"text":"x","snapshot_path": root.join("missing.jpg"), "video_path": root.join("missing.mp4")});
        let m2 = payload_to_message(&p2);
        assert!(m2.image_jpeg.is_none());
        assert!(m2.video_path.is_none());
    }

    #[test]
    fn logger_appends_and_rotates_over_cap() {
        let root = temp_root("log");
        let p = root.join("agent.log");
        let lg = Logger::new(p.clone(), 2048);
        lg.info("first line");
        assert!(fs::read_to_string(&p).unwrap().contains("first line"));
        for i in 0..80 {
            lg.info(&format!("padding line {i} 0123456789012345678901234567890123456789"));
        }
        assert!(p.with_extension("log.old").exists(), "超过上限应滚动出 .old");
    }

    #[test]
    fn media_config_from_app_defaults_resolves_paths() {
        let app = AppConfig::default();
        let m = media_config_from(&app, Path::new("D:/proj")).unwrap();
        assert!(m.detector.onnx_model.starts_with("D:/proj/models/"), "{}", m.detector.onnx_model);
        assert!(m.snapshot.dir.starts_with("D:/proj/data/captures"), "{}", m.snapshot.dir);
        assert_eq!(m.detector.trigger_frames, 3);
    }

    #[test]
    fn camera_relative_source_resolved_against_root_and_finiteness() {
        let root = temp_root("rel-source");
        std::fs::create_dir_all(root.join("videos")).unwrap();
        std::fs::write(root.join("videos/loop.mp4"), b"dummy").unwrap();
        let cfg_path = root.join("config.yaml");
        std::fs::write(&cfg_path, "camera:\n  source: videos/loop.mp4\n").unwrap();
        let s = load_agent_settings(&root, &cfg_path, None, true, None).unwrap();
        assert_eq!(s.source.replace('\\', "/"), root.join("videos/loop.mp4").to_string_lossy().replace('\\', "/"));

        std::fs::write(&cfg_path, "camera:\n  source: 'rtsp://127.0.0.1:8554/live'\n").unwrap();
        let s2 = load_agent_settings(&root, &cfg_path, None, true, None).unwrap();
        assert_eq!(s2.source, "rtsp://127.0.0.1:8554/live");

        assert!(is_finite_source("images:/tmp/a"));
        assert!(is_finite_source("ffmpeg:a.mp4"));
        assert!(!is_finite_source("rtsp://127.0.0.1:8554/test"));
        assert!(!is_finite_source("videos/loop.mp4"));
        assert!(!is_finite_source("device:0"));

        std::fs::write(&cfg_path, "camera:\n  source: 'C:\\videos\\abs.mp4'\n").unwrap();
        let s3 = load_agent_settings(&root, &cfg_path, None, true, None).unwrap();
        assert_eq!(s3.source, "C:\\videos\\abs.mp4", "Windows 盘符路径不当成 scheme");
    }

    #[test]
    fn media_config_from_delegates_to_shared_helper() {
        let app = AppConfig::default();
        let a = media_config_from(&app, Path::new("D:/proj")).unwrap();
        let b = rw_media::media_config_from_app(&app, Path::new("D:/proj")).unwrap();
        assert_eq!(a.detector.onnx_model, b.detector.onnx_model);
        assert_eq!(a.snapshot.dir, b.snapshot.dir);
        assert_eq!(a.record.ffmpeg, b.record.ffmpeg);
        assert_eq!(a.camera.fps, b.camera.fps);
    }

    #[test]
    fn relative_unmounted_video_source_resolves_to_root() {
        let root = Path::new("D:/t3-unmounted-root");
        let bare = resolve_local_camera_source(root, "loop.mp4");
        assert!(Path::new(&bare).is_absolute(), "裸文件名应解析为绝对路径: {bare}");
        assert_eq!(PathBuf::from(&bare), root.join("loop.mp4"), "文件未挂载也应落在 root 下");

        let rel = resolve_local_camera_source(root, "videos/sub/loop.mkv");
        assert_eq!(PathBuf::from(&rel), root.join("videos/sub/loop.mkv"));

        assert_eq!(resolve_local_camera_source(root, "rtsp://user:p@h/loop.mp4"), "rtsp://user:p@h/loop.mp4");
        assert_eq!(resolve_local_camera_source(root, "images:loop.mp4"), "images:loop.mp4");
        assert_eq!(resolve_local_camera_source(root, "ffmpeg:loop.mp4"), "ffmpeg:loop.mp4");
        assert_eq!(resolve_local_camera_source(root, "device:loop.mp4"), "device:loop.mp4");
        assert_eq!(resolve_local_camera_source(root, "C:/abs/loop.mp4"), "C:/abs/loop.mp4");
    }

    #[test]
    fn capture_opened_log_line_masks_rtsp_password() {
        let line = capture_opened_log_line("rtsp://user:topsecret123@192.168.1.64:554/live");
        assert!(!line.contains("topsecret123"), "日志不能落明文密码: {line}");
        assert!(line.contains("rtsp://user:***@192.168.1.64:554/live"), "应保留掩码来源便于定位: {line}");
        assert!(line.contains("capture source opened:"));
    }

    #[test]
    fn voice_and_heartbeat_settings_parse_and_wire() {
        use rw_aux::voice::{should_speak_alert, VoiceConfig};
        let root = temp_root("aux-settings");
        let cfg_path = root.join("config.yaml");
        std::fs::write(&cfg_path, "{}\n").unwrap();
        let s = load_agent_settings(&root, &cfg_path, None, true, None).unwrap();
        assert!(s.voice.enabled);
        assert_eq!(s.voice.text, rw_aux::voice::DEFAULT_TEXT);
        assert!(s.voice.require_face);
        assert_eq!(s.heartbeat.url, "");
        assert_eq!(s.heartbeat.interval_minutes, 30.0);
        assert!(!s.heartbeat.configured());

        std::fs::write(
            &cfg_path,
            "voice:\n  enabled: false\n  require_face: false\n  cooldown_seconds: 5\nheartbeat:\n  interval_minutes: 7\nmonitor:\n  heartbeat_url: 'http://127.0.0.1:9/ping'\n  heartbeat_timeout_seconds: 2\n",
        )
        .unwrap();
        let s2 = load_agent_settings(&root, &cfg_path, None, true, None).unwrap();
        assert!(!s2.voice.enabled);
        assert!(!s2.voice.require_face);
        assert_eq!(s2.voice.cooldown_seconds, 5.0);
        assert_eq!(s2.heartbeat.url, "http://127.0.0.1:9/ping");
        assert_eq!(s2.heartbeat.interval_minutes, 7.0);
        assert_eq!(s2.heartbeat.timeout_seconds, 2);
        assert!(s2.heartbeat.configured());

        // 接线判定：开关 / 告警类型 / require_face
        let on = VoiceConfig::default();
        assert!(should_speak_alert(&on, "owner_enter", true));
        assert!(should_speak_alert(&on, "known_enter", true));
        assert!(should_speak_alert(&on, "stranger_enter", true));
        assert!(!should_speak_alert(&on, "stranger_enter", false));
        assert!(!should_speak_alert(&s2.voice, "stranger_enter", true), "enabled=false 不播");
        let mut no_face_req = on.clone();
        no_face_req.require_face = false;
        assert!(should_speak_alert(&no_face_req, "stranger_enter", false));
        assert!(!should_speak_alert(&on, "blocked_enter", true));
    }
}

#[cfg(test)]
mod desired_state_tests {
    use super::*;
    use crate::pipeline::test_support::temp_root;

    #[test]
    fn desired_state_path_is_under_var_state() {
        let root = Path::new("D:/tmp/rw-desired");
        assert_eq!(desired_state_path(root), state_dir(root).join("desired_state.json"));
        assert_eq!(guardian_pid_path(root), state_dir(root).join("guardian.pid"));
    }

    #[test]
    fn desired_roundtrip_and_missing_or_corrupt_defaults_false() {
        let root = temp_root("desired");
        assert!(!read_desired(&root), "缺失 → false");
        write_desired(&root, true).unwrap();
        assert!(read_desired(&root));
        let s = fs::read_to_string(desired_state_path(&root)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["desired"], true, "{s}");
        assert!(v["updated_ms"].as_i64().unwrap() > 0, "{s}");
        write_desired(&root, false).unwrap();
        assert!(!read_desired(&root), "覆盖写 false");
        fs::write(desired_state_path(&root), "{not json").unwrap();
        assert!(!read_desired(&root), "损坏 → false");
    }

    #[test]
    fn guardian_pid_roundtrip_and_conditional_remove() {
        let root = temp_root("gpid");
        assert_eq!(read_guardian_pid(&root), None);
        write_guardian_pid(&root, 4321).unwrap();
        assert_eq!(read_guardian_pid(&root), Some(4321));
        assert_eq!(fs::read_to_string(guardian_pid_path(&root)).unwrap().trim(), "4321");
        remove_guardian_pid_if(&root, 9999);
        assert_eq!(read_guardian_pid(&root), Some(4321), "pid 不匹配不动");
        remove_guardian_pid_if(&root, 4321);
        assert_eq!(read_guardian_pid(&root), None);
        fs::write(guardian_pid_path(&root), "garbage").unwrap();
        assert_eq!(read_guardian_pid(&root), None, "纯文本非法 → None");
    }

    struct OutboxMockTransport {
        json_calls: std::sync::atomic::AtomicUsize,
        multipart_calls: std::sync::atomic::AtomicUsize,
        form_calls: std::sync::atomic::AtomicUsize,
    }
    impl OutboxMockTransport {
        fn total(&self) -> usize {
            self.json_calls.load(Ordering::SeqCst)
                + self.multipart_calls.load(Ordering::SeqCst)
                + self.form_calls.load(Ordering::SeqCst)
        }
    }
    fn mock_ok_json(body: &str) -> rw_core::notify::HttpResponse {
        rw_core::notify::HttpResponse { status: 200, body: body.to_string() }
    }
    impl Transport for OutboxMockTransport {
        fn post_json(&self, _url: &str, _body: &Value, _t: u64) -> Result<rw_core::notify::HttpResponse, String> {
            self.json_calls.fetch_add(1, Ordering::SeqCst);
            Ok(mock_ok_json("{\"errcode\":0}"))
        }
        fn post_form(&self, _url: &str, _fields: &[(String, String)], _t: u64) -> Result<rw_core::notify::HttpResponse, String> {
            self.form_calls.fetch_add(1, Ordering::SeqCst);
            Ok(mock_ok_json("{\"errcode\":0}"))
        }
        fn post_multipart(&self, _url: &str, _field: &str, _filename: &str, _ct: &str, _data: &[u8], _t: u64) -> Result<rw_core::notify::HttpResponse, String> {
            self.multipart_calls.fetch_add(1, Ordering::SeqCst);
            Ok(mock_ok_json("{\"errcode\":0,\"media_id\":\"media-1\"}"))
        }
    }

    #[test]
    fn outbox_worker_skips_missing_video_without_text_fallback_and_sends_existing_video() {
        use rw_core::config::NotifyConfig;
        use rw_core::outbox::{Outbox, OutboxSettings, OutboxStatus};
        use std::sync::atomic::AtomicUsize;
        let root = temp_root("outbox_video_guard");
        fs::create_dir_all(&root).unwrap();
        let ob = Outbox::open_in_memory_with_settings(OutboxSettings::default()).unwrap();
        let missing = root.join("missing.mp4");
        let p_missing = serde_json::json!({
            "kind": "video", "text": "房间录像", "video_path": missing.to_string_lossy(),
            "snapshot_path": null, "severity": "event", "ts_ms": 1
        }).to_string();
        let id_missing = ob.enqueue("wecom_bot", None, &p_missing, rw_core::now_ms()).unwrap().unwrap();

        let mp4 = root.join("ok.mp4");
        fs::write(&mp4, b"fake-mp4-bytes").unwrap();
        fs::write(format!("{}.recording", mp4.display()), b"recording").unwrap();
        let p_rec = serde_json::json!({
            "kind": "video", "text": "房间录像", "video_path": mp4.to_string_lossy(),
            "snapshot_path": null, "severity": "event", "ts_ms": 2
        }).to_string();
        let id_rec = ob.enqueue("wecom_bot", None, &p_rec, rw_core::now_ms()).unwrap().unwrap();

        let mock = Arc::new(OutboxMockTransport {
            json_calls: AtomicUsize::new(0), multipart_calls: AtomicUsize::new(0), form_calls: AtomicUsize::new(0),
        });
        let mut notify = NotifyConfig::default();
        notify.wecom_bot.webhook = "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=abc123".into();
        notify.wecom_bot.send_video = true;
        let logger = Logger::new(root.join("agent.log"), 1024 * 1024);

        process_due_once(&ob, &notify, mock.clone(), &logger).unwrap();
        assert_eq!(mock.total(), 0, "缺失或仍在录制中的视频通知绝不发送，也不降级纯文字");
        assert_ne!(ob.get(id_missing).unwrap().unwrap().status, OutboxStatus::Pending);
        assert_ne!(ob.get(id_rec).unwrap().unwrap().status, OutboxStatus::Pending);

        fs::remove_file(format!("{}.recording", mp4.display())).unwrap();
        // 补齐 Recorder::stop 正常收尾标记 .ready（代表已完成 moov 落盘的可播录像）
        fs::write(format!("{}.ready", mp4.display()), b"bytes=14").unwrap();
        let id_ok = ob.enqueue("wecom_bot", None, &p_rec, rw_core::now_ms()).unwrap().unwrap();
        process_due_once(&ob, &notify, mock.clone(), &logger).unwrap();
        assert_eq!(mock.multipart_calls.load(Ordering::SeqCst), 1, "有效视频上传发送一次");
        assert_eq!(ob.get(id_ok).unwrap().unwrap().status, OutboxStatus::Delivered);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn outbox_worker_rejects_unfinalized_mp4_with_stale_recording_and_terminal_no_retry() {
        use rw_core::config::NotifyConfig;
        use rw_core::outbox::{Outbox, OutboxSettings, OutboxStatus};
        use std::sync::atomic::AtomicUsize;
        let root = temp_root("outbox_no_ready_guard");
        fs::create_dir_all(&root).unwrap();
        let ob = Outbox::open_in_memory_with_settings(OutboxSettings::default()).unwrap();

        // 非空 mp4 + 残留 .recording（mtime 已 120s 前、过期不再 active）+ 无 .ready
        let stale_mp4 = root.join("stale.mp4");
        fs::write(&stale_mp4, b"partial-mp4-no-moov").unwrap();
        let stale_rec = format!("{}.recording", stale_mp4.display());
        fs::write(&stale_rec, b"started").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(120);
        std::fs::File::options().write(true).open(&stale_rec).unwrap().set_modified(old).unwrap();

        // 只有非空 mp4、无任何 sidecar / .ready
        let bare_mp4 = root.join("bare.mp4");
        fs::write(&bare_mp4, b"orphan-mp4").unwrap();

        let mut ids = Vec::new();
        for (i, p) in [&stale_mp4, &bare_mp4].iter().enumerate() {
            let payload = serde_json::json!({
                "kind": "video", "text": format!("房间录像{i}"), "video_path": p.to_string_lossy(),
                "snapshot_path": null, "severity": "event", "ts_ms": 100 + i as i64
            }).to_string();
            ids.push(ob.enqueue("wecom_bot", None, &payload, rw_core::now_ms()).unwrap().unwrap());
        }

        let mock = Arc::new(OutboxMockTransport {
            json_calls: AtomicUsize::new(0), multipart_calls: AtomicUsize::new(0), form_calls: AtomicUsize::new(0),
        });
        let mut notify = NotifyConfig::default();
        notify.wecom_bot.webhook = "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=abc123".into();
        notify.wecom_bot.send_video = true;
        let logger = Logger::new(root.join("agent.log"), 1024 * 1024);

        process_due_once(&ob, &notify, mock.clone(), &logger).unwrap();
        assert_eq!(mock.total(), 0, "缺 .ready 的半成品录像绝不外发");
        for id in &ids {
            let item = ob.get(*id).unwrap().unwrap();
            assert_eq!(item.status, OutboxStatus::FailedPermanent, "应标记永久跳过终态: {}", item.last_error);
            assert!(item.last_error.contains(".ready"), "失败原因应指出缺 .ready: {}", item.last_error);
        }
        // 终态后未来时间也不再被 due 取出、不再重试
        assert!(ob.due(rw_core::now_ms() + 3_600_000, 10).unwrap().is_empty());
        process_due_once(&ob, &notify, mock.clone(), &logger).unwrap();
        assert_eq!(mock.total(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn role_mutex_name_normalizes_root_and_separates_roles() {
        let a = role_mutex_name("guard", Path::new("C:/Users/Alec/Room-Watch/"));
        let b = role_mutex_name("guard", Path::new("c:\\users\\alec\\room-watch\\."));
        assert_eq!(a, b, "大小写/斜杠/末尾斜杠归一后同名");
        assert!(a.starts_with("Local\\room-watch-guard-"), "{a}");
        let w = role_mutex_name("watch", Path::new("C:/Users/Alec/room-watch"));
        assert_ne!(a, w, "guard 与 watch 互斥体名不同");
        let c = role_mutex_name("guard", Path::new("C:/Users/Bob/room-watch"));
        assert_ne!(a, c, "不同 root 不同互斥体");
    }

    #[cfg(windows)]
    #[test]
    fn named_mutex_contention_within_process_and_release_on_drop() {
        let name = role_mutex_name("unit-test-mutex", &crate::pipeline::test_support::temp_root("mtx"));
        let g1 = acquire_named_mutex(&name);
        assert!(g1.acquired(), "第一次获取应成功");
        let g2 = acquire_named_mutex(&name);
        assert!(!g2.acquired(), "第二次获取应检测到 ERROR_ALREADY_EXISTS");
        drop(g2);
        drop(g1);
        let g3 = acquire_named_mutex(&name);
        assert!(g3.acquired(), "释放句柄后再次获取应成功");
    }

    #[test]
    fn cooldown_and_person_leave_reentry_semantics() {
        let mut t = TriggerTracker::new(3);
        let mut now_s = 100.0;
        let mut last_trigger: Option<f64> = None;
        let fire = |has_person: bool, now_s: f64, last_trigger: &mut Option<f64>, t: &mut TriggerTracker| {
            let entered = t.observe(has_person);
            if should_emit_trigger(entered, *last_trigger, now_s, 30.0) {
                *last_trigger = Some(now_s);
                return true;
            }
            false
        };
        assert!(!fire(true, now_s, &mut last_trigger, &mut t));
        now_s += 0.5;
        assert!(!fire(true, now_s, &mut last_trigger, &mut t));
        now_s += 0.5;
        assert!(fire(true, now_s, &mut last_trigger, &mut t));
        // 冷却期内人离开再回来：tracker 能再次 entered，但 cooldown 拦截
        assert!(!fire(false, now_s + 1.0, &mut last_trigger, &mut t));
        now_s += 1.0;
        assert!(!fire(true, now_s, &mut last_trigger, &mut t));
        now_s += 0.5;
        assert!(!fire(true, now_s, &mut last_trigger, &mut t));
        now_s += 0.5;
        assert!(!fire(true, now_s, &mut last_trigger, &mut t), "冷却期内不重复触发");
        // 冷却结束后人再走再进 → 触发
        now_s += 60.0;
        assert!(!fire(false, now_s, &mut last_trigger, &mut t));
        now_s += 0.5;
        assert!(!fire(true, now_s, &mut last_trigger, &mut t));
        now_s += 0.5;
        assert!(!fire(true, now_s, &mut last_trigger, &mut t));
        now_s += 0.5;
        assert!(fire(true, now_s, &mut last_trigger, &mut t), "人离开后再进入且过冷却必须能触发");
    }
}


#[cfg(test)]
mod notify_t2_tests {
    use super::*;
    use crate::pipeline::test_support::*;
    use rw_core::outbox::{OutboxSettings, OutboxStatus};
    use std::sync::atomic::AtomicUsize;

    struct CountingT {
        calls: AtomicUsize,
    }
    impl Transport for CountingT {
        fn post_json(&self, _u: &str, _b: &Value, _t: u64) -> Result<rw_core::notify::HttpResponse, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(rw_core::notify::HttpResponse { status: 200, body: r#"{"errcode":0}"#.into() })
        }
        fn post_form(&self, _u: &str, _f: &[(String, String)], _t: u64) -> Result<rw_core::notify::HttpResponse, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(rw_core::notify::HttpResponse { status: 200, body: "ok".into() })
        }
        fn post_multipart(&self, _u: &str, _f: &str, _fn: &str, _ct: &str, _d: &[u8], _t: u64) -> Result<rw_core::notify::HttpResponse, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(rw_core::notify::HttpResponse { status: 200, body: r#"{"errcode":0,"media_id":"m"}"#.into() })
        }
    }

    #[test]
    fn process_due_once_skips_disabled_or_events_off_before_video_check() {
        let root = temp_root("skip_disabled");
        fs::create_dir_all(&root).unwrap();
        let ob = Outbox::open_in_memory_with_settings(OutboxSettings::default()).unwrap();
        let now = rw_core::now_ms();
        let id_disabled_ch = ob.enqueue("wecom_bot", None, r#"{"text":"hi"}"#, now).unwrap().unwrap();
        // 录像文件不存在：若先查视频会落 failed_permanent，先查开关则应为 expired
        let missing_vid = serde_json::json!({"kind":"video","text":"v","video_path": root.join("no.mp4").to_string_lossy()}).to_string();
        let id_events_off_vid = ob.enqueue("wecom_bot", None, &missing_vid, now).unwrap().unwrap();
        let id_wx_off = ob.enqueue("wxpusher", None, r#"{"text":"wx"}"#, now).unwrap().unwrap();

        let mut notify = NotifyConfig::default();
        notify.channels = Some(vec!["wecom_bot".into(), "wxpusher".into()]);
        notify.wecom_bot.events = false; // wecom events=false
        notify.wxpusher.events = true;   // wxpusher 在 channels 里但 wx 文本项想测 channels 去除 → 另测
        // id_disabled_ch 用单独一轮：先把 channels 只留 wxpusher，wecom events=true，验证不在 effective_channels 也跳过
        let mut notify1 = notify.clone();
        notify1.channels = Some(vec!["wxpusher".into()]);
        notify1.wecom_bot.events = true;
        notify1.wxpusher.events = false;
        // 第一轮：channels=[wxpusher]（wecom 被移除）、wecom events=true、wxpusher events=false
        let mock = Arc::new(CountingT { calls: AtomicUsize::new(0) });
        let logger = Logger::new(root.join("agent.log"), 1024 * 1024);
        let n = process_due_once(&ob, &notify1, mock.clone(), &logger).unwrap();
        assert_eq!(n, 3, "三条被跳过项都计入返回处理数");
        assert_eq!(mock.calls.load(Ordering::SeqCst), 0, "被禁用/events=false 项绝不发 HTTP");
        for id in [id_disabled_ch, id_events_off_vid, id_wx_off] {
            let item = ob.get(id).unwrap().unwrap();
            assert_eq!(item.status, OutboxStatus::Expired, "id={id} 应为 skipped→expired: {}", item.last_error);
            assert_eq!(item.attempts, 0);
            assert!(item.last_error.contains("disabled") || item.last_error.contains("events=false"), "{}", item.last_error);
        }
        assert!(ob.due(rw_core::now_ms() + 60_000, 10).unwrap().is_empty(), "expired 不再被 due 取出");

        // 恢复全部开启后也不会重投已 expired 项
        let n2 = process_due_once(&ob, &NotifyConfig::default(), mock.clone(), &logger).unwrap();
        assert_eq!(n2, 0);
        assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn notify_config_hot_reload_poll_state_machine() {
        use std::cell::Cell;
        let dir = temp_root("notify_hot_reload");
        fs::create_dir_all(&dir).unwrap();
        let main = dir.join("config.yaml");
        let local = dir.join("config.local.yaml");
        fs::write(&main, "notify:\n  channels: ['wecom_bot']\n").unwrap();
        let mut state = NotifyReloadState::default();
        let calls = Cell::new(0usize);
        let mut loader = || {
            calls.set(calls.get() + 1);
            let app = rw_core::load_config_with_root(&main, Some(&dir))?;
            Ok(app.notify)
        };

        match poll_notify_config(&main, &mut state, &mut loader) {
            NotifyReloadEvent::Changed(c) => assert_eq!(c.channels, Some(vec!["wecom_bot".to_string()])),
            other => panic!("首次应 Changed: {:?}", std::mem::discriminant(&other)),
        }
        assert!(matches!(poll_notify_config(&main, &mut state, &mut loader), NotifyReloadEvent::Unchanged));
        assert_eq!(calls.get(), 1, "指纹不变不调用 loader");

        fs::write(&local, "notify:\n  channels: []\n").unwrap();
        match poll_notify_config(&main, &mut state, &mut loader) {
            NotifyReloadEvent::Changed(c) => assert_eq!(c.channels, Some(vec![])),
            _ => panic!("local 变更应 Changed"),
        }
        assert!(matches!(poll_notify_config(&main, &mut state, &mut loader), NotifyReloadEvent::Unchanged), "last_good_fp 已更新");

        fs::write(&local, "notify:\n  channels: [unclosed-bad-yaml\n").unwrap();
        match poll_notify_config(&main, &mut state, &mut loader) {
            NotifyReloadEvent::Failed(e) => assert!(!e.is_empty()),
            _ => panic!("坏 YAML 应 Failed"),
        }
        assert!(matches!(poll_notify_config(&main, &mut state, &mut loader), NotifyReloadEvent::SkippedFailed), "相同坏指纹只报一次错");
        assert_eq!(calls.get(), 3, "首次 + local 变更 + 坏文件各一次 loader，坏指纹不重复调用");

        fs::write(&local, "notify:\n  channels: ['webhook']\n").unwrap();
        match poll_notify_config(&main, &mut state, &mut loader) {
            NotifyReloadEvent::Changed(c) => assert_eq!(c.channels, Some(vec!["webhook".to_string()])),
            _ => panic!("修复后指纹变化应恢复 Changed"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    fn policy_out(ts: i64) -> rw_core::policy::PolicyOutput {
        let sig = rw_core::policy::EnterSignal {
            ts_ms: ts, kind: rw_vision::PersonKind::Stranger, name: None, cluster: None,
            hits: 1, person_id: None, snapshot_path: None, video_path: None,
        };
        rw_core::policy::compose_enter(&sig)
    }

    #[test]
    fn shared_notify_handle_and_set_notify_switch_fanout_live() {
        let root = temp_root("shared_notify");
        let shared: SharedNotifyConfig = Arc::new(std::sync::RwLock::new(NotifyConfig::default()));
        let mut p = Pipeline::with_parts(parts(&root, false, "alert", FakeRecognizer::new(vec![])));

        {
            let mut c = shared.write().unwrap();
            c.channels = Some(vec!["wecom_bot".into()]);
        }
        p.set_notify(shared.read().unwrap().clone());
        let (_, _, e1) = p.persist_output(&policy_out(10_000_000), 10_000_000, None, None).unwrap();
        assert_eq!(e1.len(), 1);
        assert_eq!(p.outbox().get(e1[0]).unwrap().unwrap().channel, "wecom_bot");
        let pending_after_1 = p.outbox().len_pending().unwrap();

        // 运行中改为空 channels → 后续 persist_output 立即不再入队
        shared.write().unwrap().channels = Some(vec![]);
        p.set_notify(shared.read().unwrap().clone());
        let (ev2, _, e2) = p.persist_output(&policy_out(20_000_000), 20_000_000, None, None).unwrap();
        assert!(e2.is_empty(), "channels 空时不入 outbox");
        assert!(rw_core::EventStore::new(p.outbox().db().clone()).get(ev2).unwrap().is_some());
        assert_eq!(p.outbox().len_pending().unwrap(), pending_after_1);

        // 再热切换为新渠道集合 webhook → 后续入队只走 webhook
        shared.write().unwrap().channels = Some(vec!["webhook".into()]);
        p.set_notify(shared.read().unwrap().clone());
        let (_, _, e3) = p.persist_output(&policy_out(30_000_000), 30_000_000, None, None).unwrap();
        assert_eq!(e3.len(), 1);
        assert_eq!(p.outbox().get(e3[0]).unwrap().unwrap().channel, "webhook");
    }
}
