//! rw-aux：监控外围能力（语音播报 / 外部心跳 / 开机自启）。
//!
//! - [`voice`]：SAPI TTS 非阻塞队列播报（`voice` 配置段，冷却、开关、require_face 判定）
//! - [`heartbeat`]：`monitor.heartbeat_url` 定时 GET 心跳（`heartbeat.interval_minutes`）
//! - [`autostart`]：HKCU `Software\Microsoft\Windows\CurrentVersion\Run` 增/删/查
pub mod autostart;
pub mod heartbeat;
pub mod voice;
pub mod watchdog;

pub const VERSION: &str = "0.1.0";
