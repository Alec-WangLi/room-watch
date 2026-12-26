//! rw-agent：把 rw-media + rw-vision + rw-core 串成能跑的监控主循环。
//!
//! - `pipeline`：可单测的核心（抓拍 / 录像触发 / 人脸识别与陌生人聚类 / 事件+outbox）
//! - `watcher`：采集主循环、状态文件（status/last_exit/stop.request/paused）、日志、outbox worker
//! - `guardian`：守护进程（子进程异常退出按退避重启；paused/stop.request 不拉起）
//! - `control`：`rw-agent-cli` 参数解析与 watch/guard/start/stop/status 实现
pub mod control;
pub mod guardian;
pub mod pipeline;
pub mod retention_runner;
pub mod watcher;

pub const VERSION: &str = "0.1.0";
