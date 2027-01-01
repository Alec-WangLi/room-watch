//! 语音播报（SAPI TTS）。
//!
//! 实现选择：本机工具链是 `x86_64-pc-windows-gnu`（无 MSVC），直接对 `ISpVoice` 做 COM
//! 调用需要手写 vtable，成本高且容易在 GNU 工具链上出链接问题；这里用 Windows 自带的
//! PowerShell `System.Speech.Synthesis.SpeechSynthesizer`（SAPI5 的托管封装），
//! 通过**环境变量**传文案/语速/音量/语音名筛选，避免命令行转义与注入问题。
//! 后台 worker 线程顺序消费队列（`std::sync::mpsc` 有界队列，容量 4），`speak()` 不阻塞。
//!
//! 配置键来自旧 `config.yaml` 的 `voice` 段（缺省给默认值）：
//! `enabled / text / require_face / cooldown_seconds / volume / rate / voice_contains /
//! volume_mode / ensure_system_volume / restore_system_volume`。
//!
//! 音量策略：`off` 是完全不碰系统音量；`session` / `master` 本批**不实现**，解析后
//! 一律按 `off` 处理（[`VoiceConfig::effective_volume_mode`] 恒为 `"off"`，
//! [`VoiceConfig::touches_system_volume`] 恒为 `false`），README 已说明。
//!
//! 限制：无法自动判断是否真的出声，`say` 冒烟只证明调用链成功/失败清晰，可听性需人耳。
use rw_core::config::AppConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_TEXT: &str = "您已进入监控区域，请注意";
/// 队列容量：正在播时再堆 4 条，超出直接丢弃（现场不需要连听多遍）。
pub const QUEUE_CAPACITY: usize = 4;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn yf(v: &serde_yaml::Value, key: &str, default: f64) -> f64 {
    v.get(key)
        .and_then(|x| {
            x.as_f64()
                .or_else(|| x.as_u64().map(|n| n as f64))
                .or_else(|| x.as_i64().map(|n| n as f64))
        })
        .unwrap_or(default)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct VoiceRule {
    pub name: Option<String>,
    pub kind: Option<String>,
    pub cluster_id: Option<i64>,
    pub text: String,
    pub cooldown_seconds: Option<u64>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    pub enabled: bool,
    pub text: String,
    pub require_face: bool,
    pub cooldown_seconds: f64,
    pub volume: f64,
    pub rate: i32,
    pub voice_contains: String,
    pub volume_mode: String,
    pub ensure_system_volume: f64,
    pub restore_system_volume: bool,
    pub preprocess: bool,
    pub cache_dir: String,
    pub rules: Vec<VoiceRule>,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            text: DEFAULT_TEXT.to_string(),
            require_face: true,
            cooldown_seconds: 60.0,
            volume: 1.0,
            rate: 170,
            voice_contains: "Chinese".to_string(),
            volume_mode: "off".to_string(),
            ensure_system_volume: 0.0,
            restore_system_volume: true,
            preprocess: true,
            cache_dir: "var/cache/voice".to_string(),
            rules: Vec::new(),
        }
    }
}

impl VoiceConfig {
    /// 从 `rw_core::AppConfig.voice`（透传段）解析；缺省字段用旧 `config.yaml` 的默认值。
    pub fn from_app_config(app: &AppConfig) -> Self {
        let mut cfg = Self::default();
        let Some(v) = app.voice.as_ref() else {
            return cfg;
        };
        if let Some(b) = v.get("enabled").and_then(|x| x.as_bool()) {
            cfg.enabled = b;
        }
        if let Some(s) = v.get("text").and_then(|x| x.as_str()) {
            if !s.trim().is_empty() {
                cfg.text = s.to_string();
            }
        }
        if let Some(b) = v.get("require_face").and_then(|x| x.as_bool()) {
            cfg.require_face = b;
        }
        cfg.cooldown_seconds = yf(v, "cooldown_seconds", cfg.cooldown_seconds).max(0.0);
        cfg.volume = yf(v, "volume", cfg.volume).clamp(0.0, 1.0);
        if let Some(n) = v.get("rate").and_then(|x| x.as_i64()) {
            cfg.rate = n as i32;
        }
        if let Some(s) = v.get("voice_contains").and_then(|x| x.as_str()) {
            cfg.voice_contains = s.to_string();
        }
        match v.get("volume_mode") {
            Some(x) if x.is_bool() => cfg.volume_mode = "off".into(), // 未加引号的 off 被 YAML 1.1 当布尔
            Some(x) if x.is_string() => {
                cfg.volume_mode = x.as_str().unwrap_or("off").trim().to_ascii_lowercase();
            }
            _ => {}
        }
        cfg.ensure_system_volume = yf(v, "ensure_system_volume", cfg.ensure_system_volume).max(0.0);
        if let Some(b) = v.get("restore_system_volume").and_then(|x| x.as_bool()) {
            cfg.restore_system_volume = b;
        }
        if let Some(b) = v.get("preprocess").and_then(|x| x.as_bool()) {
            cfg.preprocess = b;
        }
        if let Some(s) = v.get("cache_dir").and_then(|x| x.as_str()) {
            if !s.trim().is_empty() {
                cfg.cache_dir = s.to_string();
            }
        }
        cfg.rules = parse_voice_rules(v.get("rules"));
        cfg
    }

    /// 本批只实现了 `off`：无论配置写 `session` 还是 `master`，都按 `off` 处理（不碰系统音量）。
    pub fn effective_volume_mode(&self) -> &'static str {
        "off"
    }

    pub fn touches_system_volume(&self) -> bool {
        false
    }

    /// 旧配置 `rate` 是 pyttsx3 的 words-per-minute 风格（默认 200 偏快，170 稍慢）；
    /// SAPI 的 `Rate` 是 -10..10。按 (rate-200)/20 线性折算并夹紧。
    pub fn sapi_rate(&self) -> i32 {
        (((self.rate - 200) as f64) / 20.0).round().clamp(-10.0, 10.0) as i32
    }

    /// `volume` 0.0..=1.0 映射到 SAPI `Volume` 0..=100。
    pub fn sapi_volume(&self) -> i32 {
        (self.volume * 100.0).round().clamp(0.0, 100.0) as i32
    }
}

// ---------------------------------------------------------------- 合成后端

pub trait Synthesizer: Send + 'static {
    fn speak(&mut self, text: &str, cfg: &VoiceConfig) -> Result<(), String>;
}

/// 生产后端：powershell.exe + System.Speech（SAPI5）。
pub struct PowerShellSapi;

impl Synthesizer for PowerShellSapi {
    fn speak(&mut self, text: &str, cfg: &VoiceConfig) -> Result<(), String> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use std::process::{Command, Stdio};
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Speech
$s = New-Object System.Speech.Synthesis.SpeechSynthesizer
$s.Rate = [int]$env:RW_VOICE_RATE
$s.Volume = [int]$env:RW_VOICE_VOLUME
$needle = $env:RW_VOICE_CONTAINS
if ($needle) {
  $match = $s.GetInstalledVoices() | Where-Object { $_.VoiceInfo.Name -like "*$needle*" } | Select-Object -First 1
  if ($match) { $s.SelectVoice($match.VoiceInfo.Name) }
}
$s.Speak($env:RW_VOICE_TEXT)
$s.Dispose()
"#;
            let output = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
                .env("RW_VOICE_TEXT", text)
                .env("RW_VOICE_RATE", cfg.sapi_rate().to_string())
                .env("RW_VOICE_VOLUME", cfg.sapi_volume().to_string())
                .env("RW_VOICE_CONTAINS", cfg.voice_contains.as_str())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| format!("启动 powershell SAPI 失败: {e}"))?;
            if output.status.success() {
                Ok(())
            } else {
                let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
                Err(format!(
                    "SAPI 播报失败（exit={:?}）: {}",
                    output.status.code(),
                    if err.is_empty() { "无 stderr".to_string() } else { err }
                ))
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (text, cfg);
            Err("SAPI 语音仅在 Windows 可用".to_string())
        }
    }
}

/// 一次性阻塞合成（CLI `say` 用，直接等播完；失败清晰返回）。
pub fn say_blocking(cfg: &VoiceConfig, text: &str) -> Result<(), String> {
    if !cfg.enabled {
        return Err("语音提示已关闭（voice.enabled: false）".into());
    }
    let msg = if text.trim().is_empty() { cfg.text.as_str() } else { text };
    if msg.trim().is_empty() {
        return Err("播报文案为空".into());
    }
    PowerShellSapi.speak(msg, cfg)
}

// ---------------------------------------------------------------- 按身份语音规则（纯函数）

pub fn normalize_kind(kind: &str) -> String {
    match kind.trim() {
        "owner_enter" | "owner" => "owner".to_string(),
        "known_enter" | "known" => "known".to_string(),
        "family_enter" | "family" => "family".to_string(),
        "guest_enter" | "guest" => "guest".to_string(),
        "stranger_enter" | "stranger" => "stranger".to_string(),
        other => other.to_string(),
    }
}

fn opt_str_field(m: &serde_yaml::Mapping, key: &str) -> Result<Option<String>, ()> {
    match m.get(serde_yaml::Value::String(key.to_string())) {
        None | Some(serde_yaml::Value::Null) => Ok(None),
        Some(v) => v.as_str().map(|s| {
            let t = s.trim();
            if t.is_empty() { None } else { Some(t.to_string()) }
        }).ok_or(()),
    }
}

fn parse_voice_rule(v: &serde_yaml::Value) -> Option<VoiceRule> {
    let m = v.as_mapping()?;
    let name = opt_str_field(m, "name").ok()?;
    let raw_kind = match m.get(serde_yaml::Value::String("kind".into())) {
        None | Some(serde_yaml::Value::Null) => None,
        Some(x) => Some(x.as_str()?.trim().to_string()),
    };
    let kind = match raw_kind.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => {
            let n = normalize_kind(s);
            if matches!(n.as_str(), "owner" | "family" | "guest" | "known" | "stranger") { Some(n) } else { return None }
        }
        None => None,
    };
    let cluster_id = match m.get(serde_yaml::Value::String("cluster_id".into())) {
        None | Some(serde_yaml::Value::Null) => None,
        Some(x) => Some(x.as_i64()?),
    };
    let text = match m.get(serde_yaml::Value::String("text".into())) {
        None | Some(serde_yaml::Value::Null) => String::new(),
        Some(x) => x.as_str()?.to_string(),
    };
    let cooldown_seconds = match m.get(serde_yaml::Value::String("cooldown_seconds".into())) {
        None | Some(serde_yaml::Value::Null) => None,
        Some(x) => {
            if let Some(u) = x.as_u64() {
                Some(u.min(3600))
            } else if let Some(f) = x.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
                Some((f.round() as u64).min(3600))
            } else {
                return None;
            }
        }
    };
    let enabled = match m.get(serde_yaml::Value::String("enabled".into())) {
        None | Some(serde_yaml::Value::Null) => None,
        Some(x) => Some(x.as_bool()?),
    };
    Some(VoiceRule { name, kind, cluster_id, text, cooldown_seconds, enabled })
}

fn parse_voice_rules(v: Option<&serde_yaml::Value>) -> Vec<VoiceRule> {
    v.and_then(|x| x.as_sequence())
        .map(|seq| seq.iter().filter_map(parse_voice_rule).collect())
        .unwrap_or_default()
}

pub struct VoiceIdentity<'a> {
    pub kind: &'a str,
    pub name: Option<&'a str>,
    pub cluster_id: Option<i64>,
    pub hits: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceDecision {
    pub enabled: bool,
    pub text: String,
    pub dedup_key: String,
    pub cooldown_seconds: u64,
}

fn rule_nonempty_name(r: &VoiceRule) -> Option<&str> {
    r.name.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn rule_kind(r: &VoiceRule) -> Option<String> {
    r.kind.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(normalize_kind)
}

/// 规则匹配优先级分数；不匹配返回 None。
pub fn voice_rule_match_score(r: &VoiceRule, id: &VoiceIdentity) -> Option<i32> {
    let rn = rule_nonempty_name(r);
    let rk = rule_kind(r);
    if rn.is_none() && rk.is_none() && r.cluster_id.is_none() {
        return None;
    }
    let id_kind = normalize_kind(id.kind);
    if let Some(rcid) = r.cluster_id {
        if id.cluster_id != Some(rcid) {
            return None;
        }
        if let Some(n) = rn {
            if id.name.map(str::trim) != Some(n) {
                return None;
            }
        }
        if let Some(k) = rk.as_deref() {
            if id_kind != k {
                return None;
            }
        }
        return Some(if rn.is_some() { 100 } else { 90 });
    }
    if let Some(n) = rn {
        if id.name.map(str::trim) != Some(n) {
            return None;
        }
        if let Some(k) = rk.as_deref() {
            return if id_kind == k { Some(80) } else { None };
        }
        return Some(70);
    }
    if let Some(k) = rk.as_deref() {
        return if id_kind == k { Some(40) } else { None };
    }
    None
}

fn render_voice_text(template: &str, id: &VoiceIdentity, norm_kind: &str) -> String {
    let name_fallback = match norm_kind {
        "owner" => "家人",
        "family" => "家人",
        "guest" => "访客",
        "known" => "朋友",
        "stranger" => "陌生人",
        _ => "朋友",
    };
    let name = id.name.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(name_fallback);
    let kind_label = match norm_kind {
        "owner" => "本人",
        "family" => "家人",
        "guest" => "访客",
        "known" => "熟人",
        "stranger" => "陌生人",
        _ => "访客",
    };
    template
        .replace("{name}", name)
        .replace("{kind}", kind_label)
        .replace("{hits}", &id.hits.to_string())
}

pub fn resolve_voice_decision(cfg: &VoiceConfig, id: &VoiceIdentity) -> VoiceDecision {
    let norm_kind = normalize_kind(id.kind);
    let mut matches: Vec<(i32, &VoiceRule)> = cfg.rules.iter().filter_map(|r| voice_rule_match_score(r, id).map(|s| (s, r))).collect();
    // sort_by 稳定：同分保持数组靠前顺序
    matches.sort_by(|a, b| b.0.cmp(&a.0));
    let best = matches.first().map(|m| m.1);
    let cooldown_seconds = best
        .and_then(|r| r.cooldown_seconds)
        .unwrap_or_else(|| cfg.cooldown_seconds.max(0.0).round() as u64);

    let enabled = if !cfg.enabled {
        false
    } else if norm_kind == "family" {
        // 家人：任一匹配规则显式 enabled:true 且最高优先级组内无 enabled:false 才播
        let has_explicit_enabled = matches.iter().any(|m| m.1.enabled == Some(true));
        let top_disabled = matches
            .first()
            .map(|(top, _)| matches.iter().take_while(|m| m.0 == *top).any(|m| m.1.enabled == Some(false)))
            .unwrap_or(false);
        has_explicit_enabled && !top_disabled
    } else if let Some((top, _)) = matches.first() {
        !matches.iter().take_while(|m| m.0 == *top).any(|m| m.1.enabled == Some(false))
    } else {
        true
    };

    let dedup_key = match best {
        Some(r) if rule_nonempty_name(r).is_some() => {
            format!("name:{}:{}", norm_kind, rule_nonempty_name(r).unwrap_or_default())
        }
        Some(r) if r.cluster_id.is_some() => format!("cluster:{}", r.cluster_id.unwrap_or_default()),
        _ => format!("kind:{norm_kind}"),
    };

    let raw_text = matches
        .iter()
        .map(|m| m.1)
        .filter(|r| r.enabled != Some(false))
        .map(|r| r.text.as_str())
        .find(|t| !t.trim().is_empty())
        .unwrap_or(cfg.text.as_str());
    let mut text = render_voice_text(raw_text, id, &norm_kind).trim().to_string();
    if text.is_empty() {
        text = render_voice_text(&cfg.text, id, &norm_kind).trim().to_string();
    }
    if text.is_empty() {
        text = DEFAULT_TEXT.to_string();
    }
    VoiceDecision { enabled, text, dedup_key, cooldown_seconds }
}

/// 试听专用：强制覆盖 `enabled` 而保留音量/语速/音色等参数（纯函数，不合成）。
pub fn forced_say_config(cfg: &VoiceConfig, force: bool) -> VoiceConfig {
    let mut out = cfg.clone();
    if force {
        out.enabled = true;
    }
    out
}

// ---------------------------------------------------------------- 队列 worker

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeakOutcome {
    /// 已入队，后台线程稍后播报
    Queued,
    /// voice.enabled=false
    Disabled,
    /// 同 dedup_key 在冷却窗口内
    Cooldown,
    /// 队列已满（正在播 + 4 条等待）
    QueueFull,
    /// 文案为空
    Empty,
}

enum Cmd {
    Say(String),
    Stop(SyncSender<()>),
}

#[derive(Default)]
struct Shared {
    last_error: Mutex<Option<String>>,
    spoken: AtomicU64,
}

pub fn is_in_cooldown(last_said: &HashMap<String, i64>, now_ms: i64, key: &str, cooldown_ms: i64) -> bool {
    if cooldown_ms <= 0 {
        return false;
    }
    match last_said.get(key) {
        Some(ts) => now_ms.saturating_sub(*ts) < cooldown_ms,
        None => false,
    }
}

/// 归调用方持有的语音播报器：worker 在构造时启动并常驻，配置通过 RwLock 热更新。
pub struct Voice {
    cfg: Arc<RwLock<VoiceConfig>>,
    tx: Mutex<Option<SyncSender<Cmd>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    shared: Arc<Shared>,
    /// dedup_key 最近一次入队时间（ms）
    last_said: Mutex<HashMap<String, i64>>,
}

impl Voice {
    pub fn new(cfg: VoiceConfig) -> Self {
        Self::with_synthesizer(cfg, PowerShellSapi)
    }

    pub fn with_synthesizer<S: Synthesizer>(cfg: VoiceConfig, mut synth: S) -> Self {
        let shared = Arc::new(Shared::default());
        let cfg_arc = Arc::new(RwLock::new(cfg));
        let shared_w = shared.clone();
        let cfg_w = cfg_arc.clone();
        let (tx, rx) = sync_channel::<Cmd>(QUEUE_CAPACITY);
        let handle = thread::spawn(move || worker_loop(rx, &mut synth, &cfg_w, &shared_w));
        Self {
            cfg: cfg_arc,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(handle)),
            shared,
            last_said: Mutex::new(HashMap::new()),
        }
    }

    pub fn config_snapshot(&self) -> VoiceConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 热替换配置：不重启 worker、不清 last_said 与队列。
    pub fn update_config(&self, new_cfg: VoiceConfig) {
        *self.cfg.write().unwrap_or_else(|e| e.into_inner()) = new_cfg;
    }

    pub fn speak(&self, text: &str) -> SpeakOutcome {
        self.speak_with_at(text, text, None, now_ms())
    }

    pub fn speak_at(&self, text: &str, now_ms: i64) -> SpeakOutcome {
        self.speak_with_at(text, text, None, now_ms)
    }

    pub fn speak_with(&self, text: &str, dedup_key: &str, cooldown_seconds: Option<u64>) -> SpeakOutcome {
        self.speak_with_at(text, dedup_key, cooldown_seconds, now_ms())
    }

    pub fn speak_with_at(&self, text: &str, dedup_key: &str, cooldown_seconds: Option<u64>, now_ms: i64) -> SpeakOutcome {
        let cfg = self.config_snapshot();
        if !cfg.enabled {
            return SpeakOutcome::Disabled;
        }
        let msg = if text.trim().is_empty() { cfg.text.as_str() } else { text };
        if msg.trim().is_empty() {
            return SpeakOutcome::Empty;
        }
        let cd_secs = cooldown_seconds.map(|v| v as f64).unwrap_or(cfg.cooldown_seconds);
        let cooldown_ms = (cd_secs * 1000.0).max(0.0) as i64;
        let key = if dedup_key.is_empty() { msg } else { dedup_key };
        let mut last = self.last_said.lock().unwrap_or_else(|e| e.into_inner());
        if is_in_cooldown(&last, now_ms, key, cooldown_ms) {
            return SpeakOutcome::Cooldown;
        }
        let tx = match self.tx.lock().unwrap_or_else(|e| e.into_inner()).as_ref().cloned() {
            Some(t) => t,
            None => return SpeakOutcome::Disabled,
        };
        match tx.try_send(Cmd::Say(msg.to_string())) {
            Ok(()) => {
                last.insert(key.to_string(), now_ms);
                SpeakOutcome::Queued
            }
            Err(TrySendError::Full(_)) => SpeakOutcome::QueueFull,
            Err(TrySendError::Disconnected(_)) => SpeakOutcome::Disabled,
        }
    }

    /// 等待 worker 收尾（最多 `timeout`）。返回 true 表示已确认退出。
    pub fn shutdown(&self, timeout: Duration) -> bool {
        let tx = match self.tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some(t) => t,
            None => return true,
        };
        let (ack_tx, ack_rx) = sync_channel::<()>(1);
        let sender = thread::spawn(move || {
            let _ = tx.send(Cmd::Stop(ack_tx));
        });
        match ack_rx.recv_timeout(timeout) {
            Ok(()) => {
                let _ = sender.join();
                if let Some(h) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = h.join();
                }
                true
            }
            Err(_) => false,
        }
    }

    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn spoken_count(&self) -> u64 {
        self.shared.spoken.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn worker_thread_id_for_test(&self) -> std::thread::ThreadId {
        self.worker.lock().unwrap().as_ref().expect("worker spawned").thread().id()
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_millis(150));
    }
}

fn worker_loop(rx: Receiver<Cmd>, synth: &mut dyn Synthesizer, cfg: &Arc<RwLock<VoiceConfig>>, shared: &Arc<Shared>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Say(text) => {
                let snap = cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
                match synth.speak(&text, &snap) {
                    Ok(()) => {
                        shared.spoken.fetch_add(1, Ordering::Relaxed);
                        *shared.last_error.lock().unwrap() = None;
                    }
                    Err(e) => {
                        *shared.last_error.lock().unwrap() = Some(e.clone());
                        eprintln!("rw-aux voice: 播报失败: {e}");
                    }
                }
            },
            Cmd::Stop(ack) => {
                let _ = ack.send(());
                break;
            }
        }
    }
}

// ---------------------------------------------------------------- 接线判定（纯函数）

/// 主事件里需要播报的告警类别（owner / family / guest / known / stranger 任一）。
pub fn is_alert_kind(kind: &str) -> bool {
    matches!(kind, "owner_enter" | "family_enter" | "guest_enter" | "known_enter" | "stranger_enter")
}

/// watcher 调用前判定：开关 + 告警类型 +（若 `require_face` 则必须有脸）。
pub fn should_speak_alert(cfg: &VoiceConfig, kind: &str, face_detected: bool) -> bool {
    if !cfg.enabled || !is_alert_kind(kind) {
        return false;
    }
    if cfg.require_face && !face_detected {
        return false;
    }
    true
}

// ---------------------------------------------------------------- 单测

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Condvar, Mutex as StdMutex};

    struct RecSynth {
        out: Arc<StdMutex<Vec<String>>>,
    }
    impl Synthesizer for RecSynth {
        fn speak(&mut self, text: &str, _cfg: &VoiceConfig) -> Result<(), String> {
            self.out.lock().unwrap().push(text.to_string());
            Ok(())
        }
    }

    struct FailSynth;
    impl Synthesizer for FailSynth {
        fn speak(&mut self, _text: &str, _cfg: &VoiceConfig) -> Result<(), String> {
            Err("boom".into())
        }
    }

    struct GateSynth {
        entered: Arc<StdMutex<Vec<String>>>,
        release: Arc<(StdMutex<bool>, Condvar)>,
    }
    impl Synthesizer for GateSynth {
        fn speak(&mut self, text: &str, _cfg: &VoiceConfig) -> Result<(), String> {
            self.entered.lock().unwrap().push(text.to_string());
            let (lock, cv) = &*self.release;
            let mut g = lock.lock().unwrap();
            while !*g {
                g = cv.wait(g).unwrap();
            }
            Ok(())
        }
    }

    fn cfg_on(cooldown: f64) -> VoiceConfig {
        VoiceConfig { enabled: true, cooldown_seconds: cooldown, ..VoiceConfig::default() }
    }

    #[test]
    fn default_config_matches_legacy_values() {
        let c = VoiceConfig::default();
        assert!(c.enabled);
        assert_eq!(c.text, "您已进入监控区域，请注意");
        assert!(c.require_face);
        assert_eq!(c.cooldown_seconds, 60.0);
        assert_eq!(c.volume, 1.0);
        assert_eq!(c.rate, 170);
        assert_eq!(c.voice_contains, "Chinese");
        assert_eq!(c.volume_mode, "off");
        assert_eq!(c.sapi_rate(), -2);
        assert_eq!(c.sapi_volume(), 100);
    }

    #[test]
    fn parses_legacy_voice_section_and_normalizes_volume_modes() {
        let mut app = AppConfig::default();
        app.voice = Some(
            serde_yaml::from_str(
                "enabled: false\ntext: 测试播报\nrequire_face: false\ncooldown_seconds: 12\nvolume: 0.5\nrate: 200\nvoice_contains: Huihui\nvolume_mode: session\nensure_system_volume: 70\nextra_key: 1\n",
            )
            .unwrap(),
        );
        let c = VoiceConfig::from_app_config(&app);
        assert!(!c.enabled);
        assert_eq!(c.text, "测试播报");
        assert!(!c.require_face);
        assert_eq!(c.cooldown_seconds, 12.0);
        assert_eq!(c.volume, 0.5);
        assert_eq!(c.rate, 200);
        assert_eq!(c.voice_contains, "Huihui");
        assert_eq!(c.volume_mode, "session");
        assert_eq!(c.effective_volume_mode(), "off", "session 本批按 off");
        assert!(!c.touches_system_volume());
        assert_eq!(c.sapi_volume(), 50);
        // 缺省段 / 空值
        assert_eq!(VoiceConfig::from_app_config(&AppConfig::default()).text, DEFAULT_TEXT);
        let mut app2 = AppConfig::default();
        app2.voice = Some(serde_yaml::from_str("volume_mode: master\n").unwrap());
        let c2 = VoiceConfig::from_app_config(&app2);
        assert_eq!(c2.effective_volume_mode(), "off");
        assert!(!c2.touches_system_volume());
    }

    #[test]
    fn disabled_voice_never_enqueues() {
        let out = Arc::new(StdMutex::new(Vec::new()));
        let cfg = VoiceConfig { enabled: false, ..VoiceConfig::default() };
        let v = Voice::with_synthesizer(cfg, RecSynth { out: out.clone() });
        assert_eq!(v.speak_at("hi", 0), SpeakOutcome::Disabled);
        assert!(v.shutdown(Duration::from_millis(500)));
        assert!(out.lock().unwrap().is_empty());
    }

    #[test]
    fn queue_preserves_order_and_worker_processes_all() {
        let out = Arc::new(StdMutex::new(Vec::new()));
        let v = Voice::with_synthesizer(cfg_on(0.0), RecSynth { out: out.clone() });
        assert_eq!(v.speak_at("第1条", 0), SpeakOutcome::Queued);
        assert_eq!(v.speak_at("第2条", 1), SpeakOutcome::Queued);
        assert_eq!(v.speak_at("第3条", 2), SpeakOutcome::Queued);
        assert!(v.shutdown(Duration::from_secs(3)), "排空后应正常退出");
        let got = out.lock().unwrap().clone();
        assert_eq!(got, vec!["第1条".to_string(), "第2条".to_string(), "第3条".to_string()]);
        assert_eq!(v.spoken_count(), 3);
    }

    #[test]
    fn cooldown_dedups_same_text_but_allows_other_and_expiry() {
        let out = Arc::new(StdMutex::new(Vec::new()));
        let v = Voice::with_synthesizer(cfg_on(60.0), RecSynth { out: out.clone() });
        assert_eq!(v.speak_at("A", 0), SpeakOutcome::Queued);
        assert_eq!(v.speak_at("A", 1_000), SpeakOutcome::Cooldown, "冷却内同文案不重复");
        assert_eq!(v.speak_at("B", 2_000), SpeakOutcome::Queued, "不同文案不受影响");
        assert_eq!(v.speak_at("A", 30_000), SpeakOutcome::Cooldown);
        assert_eq!(v.speak_at("A", 60_001), SpeakOutcome::Queued, "超过冷却可再播");
        assert_eq!(v.speak_at("   ", 60_002), SpeakOutcome::Queued, "空白回退默认文案");
        // 默认文案此前没播过，所以不触发 A 的冷却
        assert!(v.shutdown(Duration::from_secs(3)));
        let got = out.lock().unwrap().clone();
        assert_eq!(got, vec!["A".to_string(), "B".to_string(), "A".to_string(), DEFAULT_TEXT.to_string()]);
    }

    #[test]
    fn full_queue_drops_new_request_without_blocking() {
        let entered = Arc::new(StdMutex::new(Vec::new()));
        let release = Arc::new((StdMutex::new(false), Condvar::new()));
        let cfg = cfg_on(0.0);
        let v = Voice::with_synthesizer(
            cfg,
            GateSynth { entered: entered.clone(), release: release.clone() },
        );
        assert_eq!(v.speak_at("t1", 1), SpeakOutcome::Queued);
        // 等 worker 取走 t1 并卡在 GateSynth 里
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while entered.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(entered.lock().unwrap().as_slice(), ["t1"]);
        for i in 2..=5 {
            assert_eq!(v.speak_at(&format!("t{i}"), i as i64), SpeakOutcome::Queued);
        }
        assert_eq!(v.speak_at("t6", 6), SpeakOutcome::QueueFull, "队列满应直接丢弃");
        assert!(!v.shutdown(Duration::from_millis(100)), "worker 被阻塞时 shutdown 超时应返回 false");
        {
            let (lock, cv) = &*release;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        // 放行后由 Drop 收尾，等 worker 自然结束
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while v.spoken_count() < 5 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(v.spoken_count(), 5);
    }

    #[test]
    fn synth_error_is_recorded_not_panicked() {
        let v = Voice::with_synthesizer(cfg_on(0.0), FailSynth);
        assert_eq!(v.speak_at("x", 0), SpeakOutcome::Queued);
        assert!(v.shutdown(Duration::from_secs(2)));
        assert_eq!(v.last_error().as_deref(), Some("boom"));
        assert_eq!(v.spoken_count(), 0);
    }

    #[test]
    fn alert_wiring_respects_enabled_kind_and_require_face() {
        let mut c = cfg_on(60.0);
        c.require_face = true;
        assert!(should_speak_alert(&c, "owner_enter", true));
        assert!(should_speak_alert(&c, "known_enter", true));
        assert!(should_speak_alert(&c, "stranger_enter", true));
        assert!(!should_speak_alert(&c, "stranger_enter", false), "require_face 且无脸不播");
        assert!(!should_speak_alert(&c, "stranger_mark_prompt", true), "提醒事件不重复播");
        assert!(!should_speak_alert(&c, "blocked_enter", true));
        c.require_face = false;
        assert!(should_speak_alert(&c, "stranger_enter", false));
        c.enabled = false;
        assert!(!should_speak_alert(&c, "owner_enter", true));
    }

    fn rules_cfg(yaml: &str) -> VoiceConfig {
        let mut app = AppConfig::default();
        app.voice = Some(serde_yaml::from_str(yaml).unwrap());
        VoiceConfig::from_app_config(&app)
    }

    #[test]
    fn rules_parse_tolerantly_and_keep_global_fields() {
        let c = rules_cfg(
            "enabled: true\ntext: 全局文案\nvolume: 0.42\nrules:\n  - name: 阿强\n    kind: known\n    text: 强哥来了\n    cooldown_seconds: 9999\n  - 42\n  - kind: 123\n    text: bad\n  - kind: alien\n    text: badkind\n  - name: 坏文案\n    text: [1,2]\n  - name: 夹紧\n    kind: stranger\n    text: 夹紧\n    cooldown_seconds: 99999\n",
        );
        assert!(c.enabled);
        assert_eq!(c.text, "全局文案");
        assert!((c.volume - 0.42).abs() < 1e-6);
        assert_eq!(c.rules.len(), 2, "坏条目被跳过，合法条目保留");
        assert_eq!(c.rules[0].cooldown_seconds, Some(3600), "超上限冷却夹紧到 3600");
        assert_eq!(c.rules[1].cooldown_seconds, Some(3600));
    }

    #[test]
    fn voice_selector_priority_and_empty_selector() {
        let c = rules_cfg(
            "text: 全局\ncooldown_seconds: 60\nrules:\n  - kind: known\n    text: 类别 {name}\n  - name: 阿强\n    text: 仅名\n  - name: 阿强\n    kind: known\n    text: 名加类\n  - text: 空选择器不应命中\n",
        );
        let id = VoiceIdentity { kind: "known_enter", name: Some("阿强"), cluster_id: None, hits: 3 };
        let d = resolve_voice_decision(&c, &id);
        assert_eq!(d.text, "名加类", "name+kind(80) 优先于 name(70) 与 kind(40)");
        assert_eq!(d.dedup_key, "name:known:阿强");

        let c2 = rules_cfg(
            "text: 全局\nrules:\n  - kind: known\n    text: 类别\n  - name: 阿强\n    text: 仅名\n",
        );
        assert_eq!(resolve_voice_decision(&c2, &id).text, "仅名", "仅 name(70) 优先于仅 kind(40)");

        let c3 = rules_cfg(
            "text: 全局\nrules:\n  - name: 阿强\n    kind: known\n    text: 名加类\n  - cluster_id: 12\n    text: 仅簇\n  - cluster_id: 12\n    name: 阿强\n    text: 簇加名\n",
        );
        let idc = VoiceIdentity { kind: "known", name: Some("阿强"), cluster_id: Some(12), hits: 1 };
        assert_eq!(resolve_voice_decision(&c3, &idc).text, "簇加名", "cluster+name(100) 最高");
        let c4 = rules_cfg(
            "text: 全局\nrules:\n  - name: 阿强\n    kind: known\n    text: 名加类\n  - cluster_id: 12\n    text: 仅簇\n",
        );
        assert_eq!(resolve_voice_decision(&c4, &idc).text, "仅簇", "仅 cluster(90) 高于 name+kind(80)");
        assert_eq!(resolve_voice_decision(&c4, &idc).dedup_key, "cluster:12");

        let cnomatch = resolve_voice_decision(&c, &VoiceIdentity { kind: "stranger", name: None, cluster_id: None, hits: 1 });
        assert_eq!(cnomatch.text, "全局");
        assert_eq!(cnomatch.dedup_key, "kind:stranger");
    }

    #[test]
    fn voice_mute_and_empty_text_fallback_with_cooldown() {
        let c = rules_cfg(
            "text: 默认 {name}\ncooldown_seconds: 45\nrules:\n  - kind: known\n    text: 熟人 {name}\n  - name: 阿强\n    kind: known\n    text: ''\n    cooldown_seconds: 120\n",
        );
        let d = resolve_voice_decision(&c, &VoiceIdentity { kind: "known", name: Some("阿强"), cluster_id: None, hits: 2 });
        assert!(d.enabled);
        assert_eq!(d.text, "熟人 阿强", "空文案沿匹配列表回退到类别文案");
        assert_eq!(d.cooldown_seconds, 120, "保留最佳匹配规则的冷却覆盖");

        let mute = rules_cfg(
            "text: 全局\nrules:\n  - name: 阿强\n    kind: known\n    text: 强\n  - kind: known\n    text: 类别静音\n    enabled: false\n",
        );
        // 类别层(40) enabled:false 不属于最高优先级层(80)，不应静音
        assert!(resolve_voice_decision(&mute, &VoiceIdentity { kind: "known", name: Some("阿强"), cluster_id: None, hits: 1 }).enabled);
        // 最高层(80) enabled:false 静音
        let mute2 = rules_cfg(
            "text: 全局\nrules:\n  - kind: known\n    text: 类别\n  - name: 阿强\n    kind: known\n    enabled: false\n",
        );
        let dm = resolve_voice_decision(&mute2, &VoiceIdentity { kind: "known", name: Some("阿强"), cluster_id: None, hits: 1 });
        assert!(!dm.enabled, "最高匹配层静音规则生效");

        let off = VoiceConfig { enabled: false, ..rules_cfg("rules:\n  - kind: known\n    text: x\n") };
        assert!(!resolve_voice_decision(&off, &VoiceIdentity { kind: "known", name: None, cluster_id: None, hits: 1 }).enabled);
    }

    #[test]
    fn voice_render_fallback_words_and_dedup_identity() {
        let c = rules_cfg("text: '{name}来了，身份{kind}，第{hits}次'\nrules: []\n");
        assert_eq!(resolve_voice_decision(&c, &VoiceIdentity { kind: "owner_enter", name: None, cluster_id: None, hits: 4 }).text, "家人来了，身份本人，第4次");
        assert_eq!(resolve_voice_decision(&c, &VoiceIdentity { kind: "known", name: None, cluster_id: None, hits: 2 }).text, "朋友来了，身份熟人，第2次");
        assert_eq!(resolve_voice_decision(&c, &VoiceIdentity { kind: "stranger", name: None, cluster_id: None, hits: 1 }).text, "陌生人来了，身份陌生人，第1次");
        assert_eq!(resolve_voice_decision(&c, &VoiceIdentity { kind: "visitor", name: None, cluster_id: None, hits: 5 }).text, "朋友来了，身份访客，第5次");

        let same = rules_cfg("text: 一样的话\nrules:\n  - name: 甲\n    kind: known\n    text: 一样的话\n  - name: 乙\n    kind: known\n    text: 一样的话\n");
        let a = resolve_voice_decision(&same, &VoiceIdentity { kind: "known", name: Some("甲"), cluster_id: None, hits: 1 });
        let b = resolve_voice_decision(&same, &VoiceIdentity { kind: "known", name: Some("乙"), cluster_id: None, hits: 1 });
        assert_ne!(a.dedup_key, b.dedup_key, "同文案不同身份 dedup_key 不同");

        let mut all_blank = c.clone();
        all_blank.text = "   ".into();
        assert_eq!(resolve_voice_decision(&all_blank, &VoiceIdentity { kind: "stranger", name: None, cluster_id: None, hits: 1 }).text, DEFAULT_TEXT);
    }

    #[test]
    fn cooldown_pure_and_speak_with_dedup_override() {
        let mut map = HashMap::new();
        assert!(!is_in_cooldown(&map, 0, "k1", 10_000));
        map.insert("k1".to_string(), 0);
        assert!(is_in_cooldown(&map, 5_000, "k1", 10_000));
        assert!(!is_in_cooldown(&map, 5_000, "k2", 10_000));
        assert!(!is_in_cooldown(&map, 10_000, "k1", 10_000));
        assert!(!is_in_cooldown(&map, 5_000, "k1", 0), "冷却 0 不抑制");

        let out = Arc::new(StdMutex::new(Vec::new()));
        let v = Voice::with_synthesizer(cfg_on(60.0), RecSynth { out: out.clone() });
        assert_eq!(v.speak_with_at("同文案", "k1", Some(2), 0), SpeakOutcome::Queued);
        assert_eq!(v.speak_with_at("同文案", "k2", Some(2), 100), SpeakOutcome::Queued, "不同 key 同文案不互相抑制");
        assert_eq!(v.speak_with_at("同文案", "k1", Some(2), 1_000), SpeakOutcome::Cooldown, "覆盖冷却 2s 内抑制");
        assert_eq!(v.speak_with_at("同文案", "k1", Some(2), 2_100), SpeakOutcome::Queued, "覆盖冷却 2s 后放行（而非全局 60s）");
        assert!(v.shutdown(Duration::from_secs(3)));
        assert_eq!(out.lock().unwrap().len(), 3);
    }

    #[test]
    fn update_config_hot_swaps_without_worker_restart_or_losing_cooldown() {
        let out = Arc::new(StdMutex::new(Vec::new()));
        let mut cfg = cfg_on(60.0);
        cfg.enabled = false;
        let v = Voice::with_synthesizer(cfg, RecSynth { out: out.clone() });
        assert_eq!(v.speak("启动前静音"), SpeakOutcome::Disabled);
        let wid = v.worker_thread_id_for_test();

        let mut next = cfg_on(60.0);
        next.enabled = true;
        next.text = "新默认".into();
        v.update_config(next);
        assert_eq!(v.worker_thread_id_for_test(), wid, "热更新不重启 worker 线程");
        assert!(v.config_snapshot().enabled);
        assert_eq!(v.speak_with_at("第一条", "p:1", None, 10_000), SpeakOutcome::Queued);
        assert_eq!(v.speak_with_at("换文案", "p:1", None, 11_000), SpeakOutcome::Cooldown, "热更新不清 last_said");

        let mut next2 = v.config_snapshot();
        next2.text = "再次更新".into();
        v.update_config(next2);
        assert_eq!(v.config_snapshot().text, "再次更新");
        assert_eq!(v.speak_with_at("冷却过后", "p:1", Some(1), 20_000), SpeakOutcome::Queued);
        assert!(v.shutdown(Duration::from_secs(3)));
        assert_eq!(out.lock().unwrap().as_slice(), ["第一条".to_string(), "冷却过后".to_string()]);
    }

    #[test]
    fn force_say_config_overrides_only_enabled() {
        let mut c = VoiceConfig::default();
        c.enabled = false;
        c.volume = 0.3;
        let f = forced_say_config(&c, true);
        assert!(f.enabled);
        assert!((f.volume - 0.3).abs() < 1e-9);
        assert!(!forced_say_config(&c, false).enabled);
    }

    #[test]
    fn t4_family_guest_voice_normalize_parse_alert_and_defaults() {
        assert_eq!(normalize_kind("family_enter"), "family");
        assert_eq!(normalize_kind("family"), "family");
        assert_eq!(normalize_kind("guest_enter"), "guest");
        assert_eq!(normalize_kind("guest"), "guest");

        let base = VoiceConfig::default();
        assert!(should_speak_alert(&base, "family_enter", true), "family_enter 应过 should_speak_alert 门槛");
        assert!(should_speak_alert(&base, "guest_enter", true), "guest_enter 应过 should_speak_alert 门槛");
        assert!(!should_speak_alert(&base, "blocked_enter", true), "blocked_enter 仍不播");

        let c_parse = rules_cfg(r#"rules:
  - kind: family
    text: 家人
  - kind: guest
    text: 访客
  - kind: blocked
    text: 拉黑
  - kind: ignored
    text: 忽略
  - kind: alien
    text: 外星
"#);
        assert_eq!(c_parse.rules.len(), 2, "family/guest 规则应被解析，blocked/ignored/alien 拒绝");

        let no_rule = rules_cfg("text: '默认 {name}（{kind}）'\nrules: []\n");
        let df = resolve_voice_decision(&no_rule, &VoiceIdentity { kind: "family_enter", name: None, cluster_id: None, hits: 1 });
        assert!(!df.enabled, "family 无匹配规则默认不播");
        assert_eq!(df.text, "默认 家人（家人）");
        let df_named = resolve_voice_decision(&no_rule, &VoiceIdentity { kind: "family", name: Some("妈妈"), cluster_id: None, hits: 1 });
        assert_eq!(df_named.text, "默认 妈妈（家人）");

        let rule_none = rules_cfg(r#"text: 默认
rules:
  - kind: family
    text: 家人专属
"#);
        assert!(!resolve_voice_decision(&rule_none, &VoiceIdentity { kind: "family_enter", name: None, cluster_id: None, hits: 1 }).enabled);

        let rule_true = rules_cfg(r#"text: 默认
rules:
  - kind: family
    text: 欢迎 {name}
    enabled: true
"#);
        let dt = resolve_voice_decision(&rule_true, &VoiceIdentity { kind: "family_enter", name: None, cluster_id: None, hits: 1 });
        assert!(dt.enabled, "family 显式 enabled:true 应播");
        assert_eq!(dt.text, "欢迎 家人");

        let rule_mute = rules_cfg(r#"text: 默认
rules:
  - kind: family
    text: 类别
    enabled: true
  - name: 妈妈
    kind: family
    text: 妈妈专属
    enabled: false
"#);
        assert!(!resolve_voice_decision(&rule_mute, &VoiceIdentity { kind: "family_enter", name: Some("妈妈"), cluster_id: None, hits: 1 }).enabled);
        let rule_tie = rules_cfg(r#"text: 默认
rules:
  - name: 妈妈
    kind: family
    text: A
    enabled: true
  - name: 妈妈
    kind: family
    text: B
    enabled: false
"#);
        assert!(!resolve_voice_decision(&rule_tie, &VoiceIdentity { kind: "family_enter", name: Some("妈妈"), cluster_id: None, hits: 1 }).enabled);

        let dg = resolve_voice_decision(&no_rule, &VoiceIdentity { kind: "guest_enter", name: None, cluster_id: None, hits: 2 });
        assert!(dg.enabled, "guest 默认播");
        assert_eq!(dg.text, "默认 访客（访客）");
        assert!(resolve_voice_decision(&no_rule, &VoiceIdentity { kind: "guest", name: None, cluster_id: None, hits: 1 }).enabled);

        assert!(resolve_voice_decision(&no_rule, &VoiceIdentity { kind: "owner_enter", name: None, cluster_id: None, hits: 1 }).enabled);
        assert!(resolve_voice_decision(&no_rule, &VoiceIdentity { kind: "known_enter", name: None, cluster_id: None, hits: 1 }).enabled);
        assert!(resolve_voice_decision(&no_rule, &VoiceIdentity { kind: "stranger_enter", name: None, cluster_id: None, hits: 1 }).enabled);
        assert_eq!(resolve_voice_decision(&no_rule, &VoiceIdentity { kind: "owner_enter", name: None, cluster_id: None, hits: 1 }).text, "默认 家人（本人）");
    }

    #[test]
    fn t4_dual_impl_consistency_table() {
        let cases: Vec<(&str, Option<&str>, Option<i64>, &str, bool, &str)> = vec![
            ("owner_enter", None, None, "enabled: true\ntext: '默认 {name} {kind}'\nrules: []\n", true, "默认 家人 本人"),
            ("owner_enter", Some("爸爸"), None, "enabled: true\ntext: 默认\nrules:\n  - {name: 爸爸, kind: owner, text: '欢迎{name}', enabled: true}\n", true, "欢迎爸爸"),
            ("family_enter", None, None, "enabled: true\ntext: '默认 {name} {kind}'\nrules: []\n", false, "默认 家人 家人"),
            ("family_enter", Some("妈妈"), None, "enabled: true\ntext: 默认\nrules:\n  - {kind: family, text: '类别 {name} {kind}'}\n", false, "类别 妈妈 家人"),
            ("family_enter", None, None, "enabled: true\ntext: 默认\nrules:\n  - {kind: family, text: '类别 {name}', enabled: true}\n", true, "类别 家人"),
            ("family_enter", Some("妈妈"), None, "enabled: true\ntext: 默认\nrules:\n  - {kind: family, text: '类别', enabled: true}\n  - {name: 妈妈, kind: family, text: '专属', enabled: false}\n", false, "类别"),
            ("family_enter", Some("妈妈"), None, "enabled: true\ntext: 默认\nrules:\n  - {name: 妈妈, kind: family, text: 'A', enabled: true}\n  - {name: 妈妈, kind: family, text: 'B', enabled: false}\n", false, "A"),
            ("family_enter", None, Some(9), "enabled: true\ntext: 默认\nrules:\n  - {cluster_id: 9, kind: family, text: '簇家人 {kind}', enabled: true}\n", true, "簇家人 家人"),
            ("guest_enter", None, None, "enabled: true\ntext: '{name}（{kind}）'\nrules: []\n", true, "访客（访客）"),
            ("guest", Some("小陈"), None, "enabled: true\ntext: '默认 {name} {kind}'\nrules:\n  - {kind: guest, text: '来客 {name} {kind}', enabled: false}\n", false, "默认 小陈 访客"),
            ("known_enter", None, None, "enabled: true\ntext: '{name}（{kind}）'\nrules: []\n", true, "朋友（熟人）"),
            ("stranger_enter", None, None, "enabled: true\ntext: '{name}（{kind}）'\nrules: []\n", true, "陌生人（陌生人）"),
            ("family_enter", None, None, "enabled: false\ntext: '默认 {name}'\nrules:\n  - {kind: family, text: '家人', enabled: true}\n", false, "家人"),
        ];
        for (kind, name, cid, yaml, exp_en, exp_text) in cases {
            let cfg = rules_cfg(yaml);
            let d = resolve_voice_decision(&cfg, &VoiceIdentity { kind, name, cluster_id: cid, hits: 2 });
            assert_eq!(d.enabled, exp_en, "kind={kind} name={name:?} yaml={yaml}");
            assert_eq!(d.text, exp_text, "kind={kind} name={name:?} yaml={yaml}");
        }
    }

    fn cfg_from_yaml(yaml: &str) -> VoiceConfig {
        rules_cfg(yaml)
    }

    #[test]
    fn t4_fix1_family_enabled_all_matches_true_and_top_disabled() {
        let yaml1 = r#"enabled: true
text: 默认
rules:
  - kind: family
    text: 类别文案
    enabled: true
  - name: 妈妈
    text: 妈妈文案
"#;
        let id = VoiceIdentity { kind: "family_enter", name: Some("妈妈"), cluster_id: None, hits: 1 };
        let cfg1 = cfg_from_yaml(yaml1);
        let d1 = resolve_voice_decision(&cfg1, &id);
        assert!(d1.enabled, "低优先级 enabled:true 且高分组无 false 时 family 应播");
        assert_eq!(d1.text, "妈妈文案");

        let yaml2 = r#"enabled: true
text: 默认
rules:
  - kind: family
    text: 类别文案
    enabled: true
  - name: 妈妈
    text: 妈妈静音
    enabled: false
  - name: 妈妈
    text: 妈妈文案
"#;
        let cfg2 = cfg_from_yaml(yaml2);
        let d2 = resolve_voice_decision(&cfg2, &id);
        assert!(!d2.enabled, "最高优先级组含 enabled:false 时 family 不播");
        assert_eq!(d2.text, "妈妈文案", "禁用规则文本不参与选择，回退到未禁用的妈妈文案");

        let cfg3_off = VoiceConfig { enabled: false, ..cfg1 };
        assert!(!resolve_voice_decision(&cfg3_off, &id).enabled);
    }
}
