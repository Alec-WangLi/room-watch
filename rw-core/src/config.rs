//! 配置加载：主 YAML + 同目录 `config.local.yaml` 深合并 + 相对路径归一。
//!
//! - 纯函数 `merge_yaml` / `normalize_paths_yaml` 可单测；
//! - 核心段（vision/notify/outbox/monitor/storage/gallery）强类型；
//! - 其余段（camera/gate/detector/snapshot/record/face/identity/voice/heartbeat/guardian/health/update…）
//!   以 `serde_yaml::Value` 透传：至少无错解析，未知键容忍。
use crate::paths::resolve_from;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::path::{Path, PathBuf};

pub const LOCAL_NAME: &str = "config.local.yaml";

/// 需要归一的相对路径键（点分路径）。
pub const PATH_KEYS: &[&str] = &[
    "vision.models.det",
    "vision.models.rec",
    "vision.models.lite_det",
    "vision.models.lite_rec",
    "detector.model",
    "detector.onnx_model",
    "face.model",
    "identity.owner_file",
    "snapshot.dir",
    "storage.database",
    "storage.status",
    "voice.cache_dir",
    "guardian.watcher_log",
    "guardian.state",
    "guardian.lock",
    "guardian.history",
    "guardian.desired_state",
    "guardian.owner_lock",
    "guardian.gallery_pid",
    "guardian.gallery_log",
    "health.path",
    "health.exit_record",
    "health.fault_log",
    "outbox.database",
    "outbox.media_dir",
];

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub vision: rw_vision::VisionConfig,
    pub notify: NotifyConfig,
    pub outbox: OutboxConfig,
    pub monitor: MonitorConfig,
    pub storage: StorageConfig,
    pub gallery: GalleryConfig,
    // —— 非核心段：透传（无错解析、未知键容忍）——
    #[serde(skip_serializing_if = "Option::is_none")]
    pub camera: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detector: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behavior: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub face: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guardian: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<Value>,
}

// ---------------------------------------------------------------- notify

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyConfig {
    pub channel: String,
    pub title: String,
    /// null = 回退 `channel`；空数组 = 明确禁用；有值 = 多渠道扇出。
    pub channels: Option<Vec<String>>,
    pub wecom_bot: WeComBotConfig,
    pub wxpusher: WxPusherConfig,
    pub serverchan: ServerChanConfig,
    pub webhook: WebhookConfig,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            channel: "wecom_bot".into(),
            title: "房间有人进入".into(),
            channels: None,
            wecom_bot: WeComBotConfig::default(),
            wxpusher: WxPusherConfig::default(),
            serverchan: ServerChanConfig::default(),
            webhook: WebhookConfig::default(),
        }
    }
}

/// 生效渠道列表：`channels` 显式为 Some 时用它（空 = 全禁），否则用 `channel`（none/log 除外）。
pub fn effective_channels(cfg: &NotifyConfig) -> Vec<String> {
    let raw: Vec<String> = match &cfg.channels {
        Some(list) => list.clone(),
        None => vec![cfg.channel.clone()],
    };
    raw.into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && s != "none" && s != "log")
        .collect()
}

/// 指定渠道是否开启事件推送（大小写/首尾空白归一；未知渠道 false）。
pub fn channel_events_enabled(cfg: &NotifyConfig, channel: &str) -> bool {
    match channel.trim().to_ascii_lowercase().as_str() {
        "wecom_bot" => cfg.wecom_bot.events,
        "wxpusher" => cfg.wxpusher.events,
        "serverchan" => cfg.serverchan.events,
        "webhook" => cfg.webhook.events,
        _ => false,
    }
}

/// 实际参与事件扇出的渠道：`effective_channels` 再按各渠道 `events` 过滤。
pub fn effective_event_channels(cfg: &NotifyConfig) -> Vec<String> {
    effective_channels(cfg)
        .into_iter()
        .filter(|ch| channel_events_enabled(cfg, ch))
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WeComBotConfig {
    pub webhook: String,
    pub send_video: bool,
    pub events: bool,
    pub digest: bool,
    pub video: WeComVideoConfig,
}
impl Default for WeComBotConfig {
    fn default() -> Self {
        Self {
            webhook: String::new(),
            send_video: true,
            events: true,
            digest: false,
            video: WeComVideoConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WeComVideoConfig {
    pub max_mb: u32,
    pub width: u32,
    pub fps: u32,
    pub audio: bool,
    pub ffmpeg: Option<String>,
}
impl Default for WeComVideoConfig {
    fn default() -> Self {
        Self { max_mb: 18, width: 854, fps: 12, audio: true, ffmpeg: None }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WxPusherConfig {
    pub app_token: String,
    pub uid: String,
    pub events: bool,
    pub digest: bool,
}
impl Default for WxPusherConfig {
    fn default() -> Self {
        Self { app_token: String::new(), uid: String::new(), events: true, digest: false }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerChanConfig {
    pub sendkey: String,
    pub events: bool,
    pub digest: bool,
}
impl Default for ServerChanConfig {
    fn default() -> Self {
        Self { sendkey: String::new(), events: true, digest: false }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebhookConfig {
    pub url: String,
    pub timeout_seconds: u64,
    pub max_image_mb: f64,
    pub events: bool,
    pub digest: bool,
}
impl Default for WebhookConfig {
    fn default() -> Self {
        Self { url: String::new(), timeout_seconds: 10, max_image_mb: 1.0, events: true, digest: false }
    }
}

// ---------------------------------------------------------------- outbox

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OutboxConfig {
    pub database: String,
    pub media_dir: String,
    pub max_age_days: f64,
    pub max_total_mb: u64,
    /// 首次失败后等待（毫秒）；之后按 2 倍指数增长
    pub initial_backoff_ms: u64,
    /// 退避上限（毫秒）
    pub max_backoff_ms: u64,
    /// pending 容量上限；超出时淘汰最旧的 pending 项（标记 expired）
    pub max_pending: usize,
}
impl Default for OutboxConfig {
    fn default() -> Self {
        Self {
            database: "var/db/outbox.db".into(),
            media_dir: "var/outbox".into(),
            max_age_days: 7.0,
            max_total_mb: 2048,
            initial_backoff_ms: 5_000,
            max_backoff_ms: 86_400_000,
            max_pending: 1000,
        }
    }
}

// ---------------------------------------------------------------- monitor / storage / gallery

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorConfig {
    pub heartbeat_url: String,
    pub heartbeat_fail_url: String,
    pub heartbeat_start_url: String,
    pub heartbeat_interval_seconds: u64,
    pub heartbeat_timeout_seconds: u64,
}
impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            heartbeat_url: String::new(),
            heartbeat_fail_url: String::new(),
            heartbeat_start_url: String::new(),
            heartbeat_interval_seconds: 300,
            heartbeat_timeout_seconds: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub database: String,
    pub status: String,
    pub max_total_gb: f64,
    pub min_free_gb: f64,
    #[serde(default = "default_auto_clean")]
    pub auto_clean: bool,
    pub check_minutes: u64,
    pub protect_seconds: u64,
    pub warn_days: u64,
}
fn default_auto_clean() -> bool { true }
impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            database: "var/db/events.db".into(),
            status: "var/state/status.json".into(),
            max_total_gb: 20.0,
            min_free_gb: 3.0,
            auto_clean: true,
            check_minutes: 10,
            protect_seconds: 300,
            warn_days: 7,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GalleryConfig {
    pub host: String,
    pub port: u16,
    pub token: String,
}
impl Default for GalleryConfig {
    fn default() -> Self {
        Self { host: "127.0.0.1".into(), port: 8765, token: String::new() }
    }
}

// ---------------------------------------------------------------- merge / normalize

/// 深合并：Mapping 逐键递归，其它类型（标量/序列/类型不同）直接覆盖。纯函数。
pub fn merge_yaml(mut base: Value, over: Value) -> Value {
    merge_in_place(&mut base, over);
    base
}

pub fn merge_in_place(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Mapping(b), Value::Mapping(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(bv) => merge_in_place(bv, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

fn parse_doc(s: &str, what: &str) -> Result<Value, String> {
    if s.trim().is_empty() {
        return Ok(Value::Mapping(serde_yaml::Mapping::new()));
    }
    serde_yaml::from_str::<Value>(s).map_err(|e| format!("{what}: {e}"))
}

pub fn read_yaml_doc(path: &Path) -> Result<Value, String> {
    let s = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let v = parse_doc(&s, &format!("yaml {}", path.display()))?;
    Ok(if v.is_null() { Value::Mapping(serde_yaml::Mapping::new()) } else { v })
}

fn get_path_mut<'a>(v: &'a mut Value, path: &[&str]) -> Option<&'a mut Value> {
    let mut cur = v;
    for seg in path {
        cur = cur.as_mapping_mut()?.get_mut(Value::String((*seg).to_string()))?;
    }
    Some(cur)
}

fn set_leaf(root: &mut Value, path: &[&str], leaf: Value) {
    if path.is_empty() {
        *root = leaf;
        return;
    }
    if !root.is_mapping() {
        *root = Value::Mapping(serde_yaml::Mapping::new());
    }
    let map = root.as_mapping_mut().expect("mapping");
    let key = Value::String(path[0].to_string());
    if path.len() == 1 {
        map.insert(key, leaf);
    } else {
        let entry = map.entry(key).or_insert_with(|| Value::Mapping(serde_yaml::Mapping::new()));
        set_leaf(entry, &path[1..], leaf);
    }
}

/// 把配置里每个相对路径键归一成绝对路径（就地修改）。非字符串/空串跳过。
pub fn normalize_paths_yaml(doc: &mut Value, root: &Path) {
    for dotted in PATH_KEYS {
        let segs: Vec<&str> = dotted.split('.').collect();
        let cur = match get_path_mut(doc, &segs) {
            Some(v) => v,
            None => continue,
        };
        let raw = match cur.as_str() {
            Some(s) if !s.trim().is_empty() => s.trim().to_string(),
            _ => continue,
        };
        let resolved = resolve_from(root, &raw);
        *cur = Value::String(resolved.to_string_lossy().to_string());
    }
}

fn local_path_for(path: &Path) -> Option<PathBuf> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let cand = dir.join(LOCAL_NAME);
    if cand.is_file() { Some(cand) } else { None }
}

/// 加载配置：主 YAML → 同目录 `config.local.yaml` 深合并 → 相对路径按数据根归一。
pub fn load_config(path: &Path) -> Result<AppConfig, String> {
    load_config_with_root(path, None)
}

/// `root_override` 为 None 时数据根 = 配置文件所在目录。
pub fn load_config_with_root(path: &Path, root_override: Option<&Path>) -> Result<AppConfig, String> {
    // 先铺默认值再合并主配置/本机覆盖：默认值里的相对路径同样会被归一
    let mut doc = serde_yaml::to_value(AppConfig::default()).map_err(|e| format!("default config: {e}"))?;
    let main_doc = read_yaml_doc(path)?;
    merge_in_place(&mut doc, main_doc);
    if let Some(local) = local_path_for(path) {
        let over = read_yaml_doc(&local)?;
        merge_in_place(&mut doc, over);
    }
    let derived_root;
    let root = match root_override {
        Some(r) => r,
        None => {
            derived_root = crate::paths::DataPaths::from_config_path(path).root;
            &derived_root
        }
    };
    normalize_paths_yaml(&mut doc, root);
    let cfg: AppConfig = serde_yaml::from_value(doc).map_err(|e| format!("config schema: {e}"))?;
    Ok(cfg)
}

fn local_write_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

fn next_local_tmp_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

/// 主配置路径对应的 `config.local.yaml` 路径。
pub fn local_config_path_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(LOCAL_NAME)
}


/// `config set` 校验允许写入的已知顶层段：AppConfig 全部字段 + `ui`（rw-app 把 UI 偏好叶子写入
/// config.local.yaml，但 AppConfig 强类型不含 ui 段）。未知顶层段在 `config set` 时拒绝，
/// 主配置里的未知段保持 load 的容忍语义（只查候选 local 文档引入的段）。
pub const KNOWN_TOP_LEVEL_SECTIONS: &[&str] = &[
    "vision", "notify", "outbox", "monitor", "storage", "gallery",
    "camera", "gate", "detector", "snapshot", "record", "behavior", "face", "identity",
    "voice", "heartbeat", "guardian", "health", "update", "ui",
];

/// 纯函数：主配置 + 候选 local 合并文档的 schema 校验（复用 AppConfig 反序列化路径，与 load 同口径）。
/// 校验失败返回 Err（含具体 key 与原因），由调用方保证不落盘（原子回滚）。
pub fn validate_merged_doc(main_doc: &Value, local_doc: &Value) -> Result<(), String> {
    if let Some(local_map) = local_doc.as_mapping() {
        for (k, _) in local_map {
            if let Some(key) = k.as_str() {
                if !KNOWN_TOP_LEVEL_SECTIONS.contains(&key) {
                    return Err(format!("config set: 未知顶层段 `{key}`（拒绝写入）"));
                }
            }
        }
    }
    let defaults = serde_yaml::to_value(AppConfig::default()).map_err(|e| format!("default config: {e}"))?;
    let merged = {
        let mut d = defaults.clone();
        merge_in_place(&mut d, main_doc.clone());
        merge_in_place(&mut d, local_doc.clone());
        d
    };
    let schema_err = |d: &Value| -> Option<String> {
        serde_yaml::from_value::<AppConfig>(d.clone()).err().map(|e| e.to_string())
    };
    if let Some(e) = schema_err(&merged) {
        // 定位具体 key：先找坏顶层段，再在该段内逐叶子键定位（单叶子探针，主配置本身可通过 load 语义）
        let mut culprit = String::new();
        if let Some(m) = merged.as_mapping() {
            for (k, v) in m {
                let key = k.as_str().unwrap_or("").to_string();
                if key.is_empty() {
                    continue;
                }
                let mut probe = defaults.clone();
                merge_in_place(&mut probe, main_doc.clone());
                let mut sec = Value::Mapping(serde_yaml::Mapping::new());
                let segs: Vec<&str> = key.split('.').collect();
                set_leaf(&mut sec, &segs, v.clone());
                merge_in_place(&mut probe, sec);
                if schema_err(&probe).is_some() {
                    let mut leaves: Vec<(Vec<String>, Value)> = Vec::new();
                    collect_leaf_paths(v, &[], &mut leaves);
                    for (path, val) in leaves {
                        let mut leaf_probe = defaults.clone();
                        merge_in_place(&mut leaf_probe, main_doc.clone());
                        let mut sec2 = Value::Mapping(serde_yaml::Mapping::new());
                        let mut psegs: Vec<&str> = vec![key.as_str()];
                        psegs.extend(path.iter().map(|s| s.as_str()));
                        set_leaf(&mut sec2, &psegs, val);
                        merge_in_place(&mut leaf_probe, sec2);
                        if schema_err(&leaf_probe).is_some() {
                            culprit = format!("{key}.{}", path.join("."));
                            break;
                        }
                    }
                    if culprit.is_empty() {
                        culprit = key;
                    }
                    break;
                }
            }
        }
        if culprit.is_empty() {
            return Err(format!("config set 校验失败: {e}"));
        }
        return Err(format!("config set 校验失败: key `{culprit}`: {e}"));
    }
    Ok(())
}

/// 递归收集 mapping 的叶子路径（非 mapping 视为叶子；纯函数）。
fn collect_leaf_paths(v: &Value, prefix: &[String], out: &mut Vec<(Vec<String>, Value)>) {
    if let Value::Mapping(m) = v {
        for (k, val) in m {
            let key = k.as_str().unwrap_or("").to_string();
            if key.is_empty() {
                continue;
            }
            let mut p = prefix.to_vec();
            p.push(key);
            if val.is_mapping() {
                collect_leaf_paths(val, &p, out);
            } else {
                out.push((p, val.clone()));
            }
        }
    }
}

/// 本地配置跨进程锁文件路径：`config.local.yaml.lock`。
fn lock_path_for(local: &Path) -> PathBuf {
    let name = local
        .file_name()
        .map(|s| format!("{}.lock", s.to_string_lossy()))
        .unwrap_or_else(|| format!("{LOCAL_NAME}.lock"));
    local
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(name)
}

/// 跨进程本地配置锁：`config.local.yaml.lock` 持久锁文件上的 OS 字节锁（LockFileEx，独占阻塞），
/// 模式复用 retention.rs 清理锁先例：锁文件永不删除，句柄关闭/进程退出时自动释放，无陈旧锁竞态。
/// 打开锁文件或加锁失败时降级为仅进程内锁（T8B 报告注明）。
#[cfg(windows)]
struct LocalConfigFileLock {
    file: Option<std::fs::File>,
    overlapped: windows_sys::Win32::System::IO::OVERLAPPED,
    locked: bool,
}

#[cfg(windows)]
impl LocalConfigFileLock {
    fn degraded() -> Self {
        Self { file: None, overlapped: windows_sys::Win32::System::IO::OVERLAPPED::default(), locked: false }
    }

    fn acquire(local: &Path) -> Self {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
        let path = lock_path_for(local);
        let mut file = match std::fs::OpenOptions::new().read(true).write(true).create(true).open(&path) {
            Ok(f) => f,
            Err(_) => return Self::degraded(),
        };
        let mut overlapped = windows_sys::Win32::System::IO::OVERLAPPED::default();
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE,
                LOCKFILE_EXCLUSIVE_LOCK,
                0, 1, 0, &mut overlapped,
            )
        };
        if ok == 0 {
            return Self::degraded();
        }
        Self { file: Some(file), overlapped, locked: true }
    }
}

#[cfg(windows)]
impl Drop for LocalConfigFileLock {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        if self.locked {
            let file = self.file.as_ref().expect("locked implies file");
            unsafe {
                windows_sys::Win32::Storage::FileSystem::UnlockFileEx(
                    file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE,
                    0, 1, 0, &mut self.overlapped,
                );
            }
            self.locked = false;
        }
    }
}

#[cfg(not(windows))]
struct LocalConfigFileLock {
    _guard: Option<std::sync::MutexGuard<'static, ()>>,
}

#[cfg(not(windows))]
impl LocalConfigFileLock {
    fn degraded() -> Self {
        Self { _guard: None }
    }
    fn acquire(_local: &Path) -> Self {
        static NONWIN_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        let m = NONWIN_LOCK.get_or_init(|| std::sync::Mutex::new(()));
        match m.lock() {
            Ok(g) => Self { _guard: Some(g) },
            Err(_) => Self::degraded(),
        }
    }
}

/// 合并后的生效配置原始文档（defaults + 主配置 + config.local.yaml，相对路径按数据根归一）。
/// `config show` 用：保留 `ui` 等 AppConfig 强类型反序列化会丢弃的段，凭据打码由调用方按
/// redact.rs 既有规则（redact_yaml_value）执行。
pub fn merged_effective_doc(config_path: &Path, root_override: Option<&Path>) -> Result<Value, String> {
    let mut doc = serde_yaml::to_value(AppConfig::default()).map_err(|e| format!("default config: {e}"))?;
    merge_in_place(&mut doc, read_yaml_doc(config_path)?);
    if let Some(local) = local_path_for(config_path) {
        merge_in_place(&mut doc, read_yaml_doc(&local)?);
    }
    let derived_root;
    let root = match root_override {
        Some(r) => r,
        None => {
            derived_root = crate::paths::DataPaths::from_config_path(config_path).root;
            &derived_root
        }
    };
    normalize_paths_yaml(&mut doc, root);
    Ok(doc)
}

/// 进程内串行读-改-写 `config.local.yaml`：闭包 Err 不落盘；闭包 Ok 后唯一临时文件 + 原子 rename 替换。
pub fn update_local_config<T>(
    config_path: &Path,
    f: impl FnOnce(&mut Value) -> Result<T, String>,
) -> Result<T, String> {
    use std::io::Write;
    let _guard = local_write_lock().lock().unwrap_or_else(|e| e.into_inner());
    let local = local_config_path_for(config_path);
    // 跨进程锁：同机多进程并发写 config.local.yaml 时串行化（打开/加锁失败降级为仅进程内锁）
    let _file_lock = LocalConfigFileLock::acquire(&local);
    let mut tree = if local.is_file() {
        read_yaml_doc(&local)?
    } else {
        Value::Mapping(serde_yaml::Mapping::new())
    };
    let value = f(&mut tree)?;
    let yaml = serde_yaml::to_string(&tree).map_err(|e| format!("serialize local config: {e}"))?;
    let dir = local.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let tmp = dir.join(format!(".config.local.yaml.{}.{}.tmp", std::process::id(), next_local_tmp_seq()));
    let write_and_rename = || -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("create tmp {}: {e}", tmp.display()))?;
        file.write_all(yaml.as_bytes()).map_err(|e| format!("write tmp {}: {e}", tmp.display()))?;
        file.flush().map_err(|e| format!("flush tmp {}: {e}", tmp.display()))?;
        let _ = file.sync_all();
        drop(file);
        std::fs::rename(&tmp, &local).map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), local.display()))?;
        Ok(())
    };
    if let Err(e) = write_and_rename() {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(value)
}

fn set_local_value_leaf(doc: &mut Value, dotted_key: &str, raw_value: &str) -> Result<(), String> {
    let segs: Vec<&str> = dotted_key.split('.').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return Err("config set: 键不能为空".into());
    }
    let leaf = serde_yaml::from_str::<Value>(raw_value)
        .ok()
        .filter(|v| !v.is_mapping())
        .unwrap_or_else(|| Value::String(raw_value.to_string()));
    set_leaf(doc, &segs, leaf);
    Ok(())
}

/// `config set k=v`：只写 `config.local.yaml`（最小增量），不动主配置。
/// 写入前校验（T8B）：主配置 + 候选 local 合并文档反序列化为 AppConfig（与 load 同口径），
/// 并拒绝候选 local 引入的未知顶层段；校验失败闭包返回 Err → 不落盘（原子回滚）。
/// 主配置读不到/解析失败按现有 load 行为直接报错（不落盘）。
pub fn set_local_value(config_path: &Path, dotted_key: &str, raw_value: &str) -> Result<PathBuf, String> {
    let main_doc = read_yaml_doc(config_path)?;
    let local = local_config_path_for(config_path);
    update_local_config(config_path, |tree| {
        set_local_value_leaf(tree, dotted_key, raw_value)?;
        validate_merged_doc(&main_doc, tree)
    })?;
    Ok(local)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let d = std::env::temp_dir().join(format!("rw-core-cfg-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn merge_yaml_deep_merges_mappings_and_overrides_others() {
        let base: Value = serde_yaml::from_str(
            "notify:\n  channel: wecom_bot\n  wecom_bot:\n    webhook: PLACEHOLDER\n    send_video: true\nlist: [1, 2]\nscalar: a\n",
        )
        .unwrap();
        let over: Value = serde_yaml::from_str(
            "notify:\n  wecom_bot:\n    webhook: https://x?key=SECRET\n  title: T\nlist: [9]\nscalar: {nested: true}\n",
        )
        .unwrap();
        let merged = merge_yaml(base, over);
        assert_eq!(merged["notify"]["channel"].as_str(), Some("wecom_bot"));
        assert_eq!(merged["notify"]["title"].as_str(), Some("T"));
        assert_eq!(merged["notify"]["wecom_bot"]["webhook"].as_str(), Some("https://x?key=SECRET"));
        // 未覆盖的兄弟键保留
        assert_eq!(merged["notify"]["wecom_bot"]["send_video"].as_bool(), Some(true));
        // 序列整体替换（不逐元素合并）
        assert_eq!(merged["list"].as_sequence().unwrap().len(), 1);
        // 标量→映射直接覆盖
        assert_eq!(merged["scalar"]["nested"].as_bool(), Some(true));
    }

    #[test]
    fn normalize_paths_resolves_relative_and_keeps_absolute() {
        let mut doc: Value = serde_yaml::from_str(
            "storage:\n  database: var/db/events.db\n  status: 'C:/abs/status.json'\noutbox:\n  database: ''\n  media_dir: var/outbox\nsnapshot:\n  dir: data/captures\n",
        )
        .unwrap();
        let root = Path::new("D:/proj");
        normalize_paths_yaml(&mut doc, root);
        assert_eq!(doc["storage"]["database"].as_str(), Some("D:/proj/var/db/events.db"));
        assert_eq!(doc["storage"]["status"].as_str(), Some("C:/abs/status.json"));
        assert_eq!(doc["outbox"]["database"].as_str(), Some(""));
        assert_eq!(doc["outbox"]["media_dir"].as_str(), Some("D:/proj/var/outbox"));
        assert_eq!(doc["snapshot"]["dir"].as_str(), Some("D:/proj/data/captures"));
    }

    #[test]
    fn load_config_merges_local_keeps_defaults_and_tolerates_unknown_sections() {
        let dir = temp_dir("load");
        let main = dir.join("config.yaml");
        std::fs::write(
            &main,
            "camera:\n  index: 0\n  some_future_key: 1\nweird_section:\n  anything: [1,2]\nvision:\n  thresholds:\n    high: 0.45\nnotify:\n  channel: wecom_bot\n  wecom_bot:\n    webhook: 'https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=PLACEHOLDER'\n    video:\n      max_mb: 15\noutbox:\n  max_pending: 50\ngallery:\n  port: 9000\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("config.local.yaml"),
            "notify:\n  wecom_bot:\n    webhook: 'https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=REALKEY'\n    send_video: false\n",
        )
        .unwrap();
        let cfg = load_config(&main).unwrap();
        assert_eq!(cfg.vision.thresholds.high, 0.45);
        assert!((cfg.vision.thresholds.low - 0.30).abs() < 1e-6, "默认值保留");
        assert_eq!(cfg.notify.wecom_bot.webhook, "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=REALKEY");
        assert!(!cfg.notify.wecom_bot.send_video);
        assert_eq!(cfg.notify.wecom_bot.video.max_mb, 15, "深合并保留未覆盖键");
        assert_eq!(cfg.outbox.max_pending, 50);
        assert_eq!(cfg.gallery.port, 9000);
        assert_eq!(cfg.gallery.host, "127.0.0.1");
        // 相对路径已按配置目录归一
        assert!(Path::new(&cfg.outbox.database).is_absolute(), "{}", cfg.outbox.database);
        assert!(cfg.outbox.database.ends_with("var/db/outbox.db"));
        assert_eq!(cfg.camera.as_ref().unwrap()["some_future_key"].as_i64(), Some(1));
        assert!(cfg.storage.max_total_gb == 20.0);
        assert!(cfg.storage.auto_clean, "auto_clean 默认 true");
    }

    #[test]
    fn storage_auto_clean_serde_default_true_and_explicit_false() {
        assert!(StorageConfig::default().auto_clean);
        let c: StorageConfig = serde_yaml::from_str("max_total_gb: 10\n").unwrap();
        assert!(c.auto_clean);
        let c2: StorageConfig = serde_yaml::from_str("auto_clean: false\n").unwrap();
        assert!(!c2.auto_clean);
    }

    #[test]
    fn set_local_value_writes_only_local_and_keeps_main_intact() {
        let dir = temp_dir("set");
        let main = dir.join("config.yaml");
        let main_text = "notify:\n  channel: wecom_bot\n  wecom_bot:\n    webhook: PLACEHOLDER\n";
        std::fs::write(&main, main_text).unwrap();
        let local = set_local_value(&main, "notify.wecom_bot.webhook", "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=ABC").unwrap();
        set_local_value(&main, "gallery.port", "8899").unwrap();
        set_local_value(&main, "notify.wecom_bot.send_video", "false").unwrap();
        assert_eq!(std::fs::read_to_string(&main).unwrap(), main_text, "主配置不能改");
        let loc_doc = read_yaml_doc(&local).unwrap();
        assert_eq!(loc_doc["notify"]["wecom_bot"]["webhook"].as_str().unwrap().contains("key=ABC"), true);
        assert_eq!(loc_doc["gallery"]["port"].as_i64(), Some(8899));
        assert_eq!(loc_doc["notify"]["wecom_bot"]["send_video"].as_bool(), Some(false));
        // 重载后生效
        let cfg = load_config(&main).unwrap();
        assert_eq!(cfg.gallery.port, 8899);
        assert!(!cfg.notify.wecom_bot.send_video);
        // 本地文件只含被设置的键（最小增量）
        assert!(loc_doc.get("vision").is_none());
    }

    #[test]
    fn concurrent_set_local_value_preserves_all_writers() {
        let dir = temp_dir("concurrent_set");
        let main = dir.join("config.yaml");
        std::fs::write(&main, "gallery:\n  port: 9000\n").unwrap();
        std::fs::write(
            dir.join(LOCAL_NAME),
            "voice:\n  volume: 0.6\n  rules:\n    - name: preset\n      text: preset-text\n",
        )
        .unwrap();
        let mut handles = Vec::new();
        for t in 0..8 {
            let m = main.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..20 {
                    let key = format!("voice.stress.t{t}.k{i}");
                    set_local_value(&m, &key, &format!("{t}_{i}")).unwrap();
                }
            }));
        }
        for h in handles { h.join().unwrap(); }
        let local = dir.join(LOCAL_NAME);
        let doc: Value = serde_yaml::from_str(&std::fs::read_to_string(&local).unwrap()).unwrap();
        for t in 0..8 {
            for i in 0..20 {
                let key = format!("k{i}");
                assert_eq!(
                    doc["voice"]["stress"][format!("t{t}")][&key].as_str(),
                    Some(format!("{t}_{i}").as_str()),
                    "lost voice.stress.t{t}.k{i}"
                );
            }
        }
        assert!((doc["voice"]["volume"].as_f64().unwrap() - 0.6).abs() < 1e-9);
        assert_eq!(doc["voice"]["rules"][0]["name"].as_str(), Some("preset"));
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "tmp leftovers: {leftovers:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn update_local_config_abort_keeps_bytes_and_overwrite_replaces_atomically() {
        let dir = temp_dir("abort_overwrite");
        let main = dir.join("config.yaml");
        let local = dir.join(LOCAL_NAME);
        std::fs::write(&local, "# original comment\nvoice:\n  volume: 0.6\n").unwrap();
        let before = std::fs::read(&local).unwrap();
        let err = update_local_config(&main, |tree| {
            set_leaf(tree, &["voice", "volume"], Value::from(0.9));
            Err::<(), _>("abort".to_string())
        }).unwrap_err();
        assert_eq!(err, "abort");
        assert_eq!(std::fs::read(&local).unwrap(), before, "闭包 Err 不改磁盘字节");

        update_local_config(&main, |tree| {
            set_leaf(tree, &["voice", "volume"], Value::from(0.8));
            set_leaf(tree, &["storage", "max_total_gb"], Value::from(12));
            Ok(())
        }).unwrap();
        update_local_config(&main, |tree| {
            set_leaf(tree, &["voice", "text"], Value::String("覆盖已存在文件".into()));
            Ok(())
        }).unwrap();
        let doc: Value = serde_yaml::from_str(&std::fs::read_to_string(&local).unwrap()).unwrap();
        assert_eq!(doc["storage"]["max_total_gb"].as_i64(), Some(12));
        assert_eq!(doc["voice"]["text"].as_str(), Some("覆盖已存在文件"));

        std::fs::write(&local, "broken: [\n").unwrap();
        let bad_before = std::fs::read(&local).unwrap();
        assert!(update_local_config(&main, |t| { set_leaf(t, &["a"], Value::from(1)); Ok(()) }).is_err());
        assert_eq!(std::fs::read(&local).unwrap(), bad_before, "原文件损坏解析失败不覆盖");
        let tmp_left: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(tmp_left.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn channel_events_enabled_and_effective_event_channels_filter() {
        let mut cfg = NotifyConfig::default();
        cfg.channels = Some(vec!["WeCom_Bot".into(), " wxpusher ".into(), "webhook".into(), "serverchan".into()]);
        cfg.wecom_bot.events = false;
        cfg.wxpusher.events = true;
        cfg.webhook.events = false;
        cfg.serverchan.events = true;
        assert!(!channel_events_enabled(&cfg, " wecom_bot "));
        assert!(!channel_events_enabled(&cfg, "WECOM_BOT"));
        assert!(channel_events_enabled(&cfg, "wxpusher"));
        assert!(!channel_events_enabled(&cfg, "Webhook"));
        assert!(channel_events_enabled(&cfg, " serverchan"));
        assert!(!channel_events_enabled(&cfg, "none"));
        assert!(!channel_events_enabled(&cfg, "unknown"));
        assert_eq!(effective_event_channels(&cfg), vec!["wxpusher".to_string(), "serverchan".to_string()]);

        cfg.channels = None;
        cfg.channel = " wecom_bot ".into();
        assert!(effective_event_channels(&cfg).is_empty(), "回退 channel 的 events=false 时不得投递");
    }

    #[test]
    fn digest_defaults_false_in_defaults_and_yaml_without_digest() {
        let n = NotifyConfig::default();
        assert!(!n.wecom_bot.digest && !n.wxpusher.digest && !n.serverchan.digest && !n.webhook.digest);
        let w: WeComBotConfig = serde_yaml::from_str("webhook: 'https://x?key=k'\n").unwrap();
        let x: WxPusherConfig = serde_yaml::from_str("app_token: a\n").unwrap();
        let s: ServerChanConfig = serde_yaml::from_str("sendkey: s\n").unwrap();
        let h: WebhookConfig = serde_yaml::from_str("url: 'https://x'\n").unwrap();
        assert!(!w.digest && !x.digest && !s.digest && !h.digest, "serde 缺省 digest 应为 false");
        let legacy: WeComBotConfig = serde_yaml::from_str("digest: true\n").unwrap();
        assert!(legacy.digest, "旧配置显式 digest 键仍兼容解析");
        let dir = temp_dir("digest_default");
        let main = dir.join("config.yaml");
        std::fs::write(&main, "notify:\n  wecom_bot:\n    events: true\n").unwrap();
        let loaded = load_config(&main).unwrap();
        assert!(!loaded.notify.wecom_bot.digest && !loaded.notify.wxpusher.digest && !loaded.notify.serverchan.digest && !loaded.notify.webhook.digest);
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn t8b_validate_merged_doc_accepts_valid_and_rejects_bad() {
        let main: Value = serde_yaml::from_str("gallery:\n  port: 8765\n").unwrap();
        let ok_local: Value = serde_yaml::from_str("monitor:\n  heartbeat_interval_seconds: 60\n").unwrap();
        assert!(validate_merged_doc(&main, &ok_local).is_ok(), "合法值必须通过");
        let bad_local: Value = serde_yaml::from_str("monitor:\n  heartbeat_interval_seconds: abc\n").unwrap();
        let err = validate_merged_doc(&main, &bad_local).unwrap_err();
        assert!(err.contains("heartbeat_interval_seconds"), "错误信息须含 key: {err}");
        let unknown: Value = serde_yaml::from_str("not_a_section:\n  x: 1\n").unwrap();
        let err2 = validate_merged_doc(&main, &unknown).unwrap_err();
        assert!(err2.contains("not_a_section"), "未知顶层段须拒绝: {err2}");
        // 主配置里的未知段保持 load 容忍语义（不被 set 校验连带拒绝）
        let main_weird: Value = serde_yaml::from_str("weird_section:\n  anything: 1\ngallery:\n  port: 1\n").unwrap();
        assert!(validate_merged_doc(&main_weird, &ok_local).is_ok());
    }

    #[test]
    fn t8b_known_top_level_sections_cover_appconfig_fields() {
        let def = serde_yaml::to_value(AppConfig::default()).unwrap();
        for (k, _) in def.as_mapping().unwrap() {
            let key = k.as_str().unwrap();
            assert!(KNOWN_TOP_LEVEL_SECTIONS.contains(&key), "AppConfig 段 `{key}` 未列入 KNOWN_TOP_LEVEL_SECTIONS");
        }
        assert!(KNOWN_TOP_LEVEL_SECTIONS.contains(&"ui"), "ui 段必须允许写入（rw-app UI 偏好落在 config.local.yaml）");
    }

    #[test]
    fn t8b_set_local_value_rejects_bad_type_atomically() {
        let dir = temp_dir("t8b-set-bad");
        let main = dir.join("config.yaml");
        std::fs::write(&main, "monitor:\n  heartbeat_interval_seconds: 300\n").unwrap();
        std::fs::write(dir.join(LOCAL_NAME), "gallery:\n  port: 8765\n").unwrap();
        let before = std::fs::read(dir.join(LOCAL_NAME)).unwrap();
        let err = set_local_value(&main, "monitor.heartbeat_interval_seconds", "abc").unwrap_err();
        assert!(err.contains("heartbeat_interval_seconds"), "{err}");
        assert_eq!(std::fs::read(dir.join(LOCAL_NAME)).unwrap(), before, "校验失败不落盘");
        // 合法值仍可写入并生效
        set_local_value(&main, "monitor.heartbeat_interval_seconds", "60").unwrap();
        let cfg = load_config(&main).unwrap();
        assert_eq!(cfg.monitor.heartbeat_interval_seconds, 60);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn t8b_cross_process_file_lock_serializes_writers() {
        let dir = temp_dir("t8b-filelock");
        let main = dir.join("config.yaml");
        std::fs::write(&main, "gallery:\n  port: 9000\n").unwrap();
        let mut handles = Vec::new();
        for t in 0..2 {
            let m = main.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..50 {
                    set_local_value(&m, &format!("voice.stress.t{t}.k{i}"), &format!("{t}_{i}")).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let doc: Value = serde_yaml::from_str(&std::fs::read_to_string(dir.join(LOCAL_NAME)).unwrap()).unwrap();
        for t in 0..2 {
            for i in 0..50 {
                assert_eq!(
                    doc["voice"]["stress"][format!("t{t}")][format!("k{i}")].as_str(),
                    Some(format!("{t}_{i}").as_str()),
                    "并发丢失 voice.stress.t{t}.k{i}"
                );
            }
        }
        assert!(dir.join("config.local.yaml.lock").is_file(), "应存在跨进程锁文件 config.local.yaml.lock");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn t8b_merged_effective_doc_keeps_ui_section() {
        let dir = temp_dir("t8b-show-doc");
        let main = dir.join("config.yaml");
        std::fs::write(&main, "gallery:\n  port: 8765\n").unwrap();
        std::fs::write(dir.join(LOCAL_NAME), "ui:\n  theme: dark\n").unwrap();
        let doc = merged_effective_doc(&main, None).unwrap();
        assert_eq!(doc["ui"]["theme"].as_str(), Some("dark"), "合并文档必须保留 ui 段（AppConfig 强类型反序列化会丢弃）");
        assert_eq!(doc["gallery"]["port"].as_i64(), Some(8765));
        std::fs::remove_dir_all(&dir).ok();
    }

}
