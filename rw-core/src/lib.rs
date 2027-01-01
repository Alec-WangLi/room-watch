//! rw-core：监控主干离线可测部分
//! - `config`：主配置 + `config.local.yaml` 深合并 + 相对路径归一
//! - `redact`：凭据打码
//! - `event` / `store`：事件模型 + SQLite（events + outbox + schema version）
//! - `outbox`：持久化发件箱（指数退避 / 永久失败终态 / 容量淘汰）
//! - `notify`：渠道（wecom_bot / webhook / wxpusher / serverchan）+ 可注入 Transport
//! - `policy`：进入事件文本与陌生人第 3 次提醒拼装
//! - `paths`：数据根推导（不写死盘符）
pub mod config;
pub mod event;
pub mod notify;
pub mod outbox;
pub mod paths;
pub mod policy;
pub mod redact;
pub mod retention;
pub mod store;

pub use config::{load_config, load_config_with_root, merge_yaml, AppConfig};
pub use event::EventRecord;
pub use notify::{build_channel, Channel, Message, Transport};
pub use outbox::{DeliveryResult, Outbox, OutboxItem, OutboxSettings, OutboxStatus};
pub use paths::{configured_data_dirs, resolve_captures_dir, resolve_outbox_db, DataPaths};
pub use policy::{compose_enter, EnterSignal, PolicyOutput};
pub use store::{Db, EventStore};

/// 当前 Unix 毫秒时间（唯一取「现在」的地方，其余全部注入 `now_ms`）。
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
