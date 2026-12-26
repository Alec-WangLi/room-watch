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
use std::sync::{Arc, Mutex};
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

// ---------------------------------------------------------------- 队列 worker

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeakOutcome {
    /// 已入队，后台线程稍后播报
    Queued,
    /// voice.enabled=false
    Disabled,
    /// 同文案在冷却窗口内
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

/// 归调用方持有的语音播报器：`clone` 便宜，但 `speak` 用 `&self`；worker 在构造时启动。
pub struct Voice {
    cfg: VoiceConfig,
    tx: Mutex<Option<SyncSender<Cmd>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    shared: Arc<Shared>,
    /// 同文案最近一次入队时间（ms）
    last_said: Mutex<HashMap<String, i64>>,
}

impl Voice {
    pub fn new(cfg: VoiceConfig) -> Self {
        Self::with_synthesizer(cfg, PowerShellSapi)
    }

    pub fn with_synthesizer<S: Synthesizer>(cfg: VoiceConfig, mut synth: S) -> Self {
        let shared = Arc::new(Shared::default());
        if !cfg.enabled {
            return Self {
                cfg,
                tx: Mutex::new(None),
                worker: Mutex::new(None),
                shared,
                last_said: Mutex::new(HashMap::new()),
            };
        }
        let worker_cfg = cfg.clone();
        let shared_w = shared.clone();
        let (tx, rx) = sync_channel::<Cmd>(QUEUE_CAPACITY);
        let handle = thread::spawn(move || worker_loop(rx, &mut synth, &worker_cfg, &shared_w));
        Self {
            cfg,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(handle)),
            shared,
            last_said: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> &VoiceConfig {
        &self.cfg
    }

    /// 非阻塞播报（使用当前时间做冷却判定）。
    pub fn speak(&self, text: &str) -> SpeakOutcome {
        self.speak_at(text, now_ms())
    }

    /// 同 [`Voice::speak`]，显式传入毫秒时间戳（单测可注入）。
    pub fn speak_at(&self, text: &str, now_ms: i64) -> SpeakOutcome {
        if !self.cfg.enabled {
            return SpeakOutcome::Disabled;
        }
        let msg = if text.trim().is_empty() { self.cfg.text.as_str() } else { text };
        if msg.trim().is_empty() {
            return SpeakOutcome::Empty;
        }
        let cooldown_ms = (self.cfg.cooldown_seconds * 1000.0).max(0.0) as i64;
        {
            let mut last = self.last_said.lock().unwrap();
            if cooldown_ms > 0 {
                if let Some(ts) = last.get(msg) {
                    if now_ms.saturating_sub(*ts) < cooldown_ms {
                        return SpeakOutcome::Cooldown;
                    }
                }
            }
            let tx = match self.tx.lock().unwrap().as_ref().cloned() {
                Some(t) => t,
                None => return SpeakOutcome::Disabled,
            };
            match tx.try_send(Cmd::Say(msg.to_string())) {
                Ok(()) => {
                    last.insert(msg.to_string(), now_ms);
                    SpeakOutcome::Queued
                }
                Err(TrySendError::Full(_)) => SpeakOutcome::QueueFull,
                Err(TrySendError::Disconnected(_)) => SpeakOutcome::Disabled,
            }
        }
    }

    /// 等待 worker 收尾（最多 `timeout`）。返回 true 表示已确认退出。
    pub fn shutdown(&self, timeout: Duration) -> bool {
        let tx = match self.tx.lock().unwrap().take() {
            Some(t) => t,
            None => return true,
        };
        let (ack_tx, ack_rx) = sync_channel::<()>(1);
        // 队列可能已满（最多 4 条待播）：用独立线程阻塞送 Stop，保证先播完已入队的再退出。
        let sender = thread::spawn(move || {
            let _ = tx.send(Cmd::Stop(ack_tx));
        });
        match ack_rx.recv_timeout(timeout) {
            Ok(()) => {
                let _ = sender.join();
                if let Some(h) = self.worker.lock().unwrap().take() {
                    let _ = h.join();
                }
                true
            }
            Err(_) => false,
        }
    }

    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error.lock().unwrap().clone()
    }

    pub fn spoken_count(&self) -> u64 {
        self.shared.spoken.load(Ordering::Relaxed)
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_millis(150));
    }
}

fn worker_loop(rx: Receiver<Cmd>, synth: &mut dyn Synthesizer, cfg: &VoiceConfig, shared: &Arc<Shared>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Say(text) => match synth.speak(&text, cfg) {
                Ok(()) => {
                    shared.spoken.fetch_add(1, Ordering::Relaxed);
                    *shared.last_error.lock().unwrap() = None;
                }
                Err(e) => {
                    *shared.last_error.lock().unwrap() = Some(e.clone());
                    eprintln!("rw-aux voice: 播报失败: {e}");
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

/// 主事件里需要播报的告警类别（owner / known / stranger 任一）。
pub fn is_alert_kind(kind: &str) -> bool {
    matches!(kind, "owner_enter" | "known_enter" | "stranger_enter")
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
}
