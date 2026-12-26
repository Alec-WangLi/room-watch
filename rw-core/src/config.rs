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
            digest: true,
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
        Self { app_token: String::new(), uid: String::new(), events: true, digest: true }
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
        Self { sendkey: String::new(), events: true, digest: true }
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
        Self { url: String::new(), timeout_seconds: 10, max_image_mb: 1.0, events: true, digest: true }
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
    pub check_minutes: u64,
    pub protect_seconds: u64,
    pub warn_days: u64,
}
impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            database: "var/db/events.db".into(),
            status: "var/state/status.json".into(),
            max_total_gb: 20.0,
            min_free_gb: 3.0,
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

/// `config set k=v`：只写 `config.local.yaml`（最小增量），不动主配置。
pub fn set_local_value(config_path: &Path, dotted_key: &str, raw_value: &str) -> Result<PathBuf, String> {
    let local = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(LOCAL_NAME);
    let mut doc = if local.is_file() { read_yaml_doc(&local)? } else { Value::Mapping(serde_yaml::Mapping::new()) };
    let segs: Vec<&str> = dotted_key.split('.').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return Err("config set: 键不能为空".into());
    }
    let leaf = serde_yaml::from_str::<Value>(raw_value)
        .ok()
        .filter(|v| !v.is_mapping())
        .unwrap_or_else(|| Value::String(raw_value.to_string()));
    set_leaf(&mut doc, &segs, leaf);
    let out = serde_yaml::to_string(&doc).map_err(|e| format!("serialize local config: {e}"))?;
    std::fs::write(&local, out).map_err(|e| format!("write {}: {e}", local.display()))?;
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
}
