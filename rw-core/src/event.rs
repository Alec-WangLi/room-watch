//! 事件模型：一次识别/提醒记录。
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventRecord {
    /// 0 = 尚未入库
    pub id: i64,
    pub ts_ms: i64,
    /// enter / demo / stranger_enter / stranger_mark_prompt / owner_enter / known_enter …
    pub kind: String,
    /// owner | known | stranger | unknown | blocked | ignored
    pub label: String,
    pub person_id: Option<i64>,
    pub cluster_id: Option<i64>,
    pub name: Option<String>,
    pub hits: u32,
    pub snapshot_path: Option<String>,
    pub video_path: Option<String>,
    pub prompt: bool,
    pub meta_json: String,
}

impl EventRecord {
    pub fn new(ts_ms: i64, kind: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: 0,
            ts_ms,
            kind: kind.into(),
            label: label.into(),
            person_id: None,
            cluster_id: None,
            name: None,
            hits: 0,
            snapshot_path: None,
            video_path: None,
            prompt: false,
            meta_json: "{}".into(),
        }
    }
}
