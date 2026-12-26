//! WxPusher：仅文字（照片留本机，不外泄到图床）。
use super::{classify_http, Channel, Message, Transport, WX_PUSHER_API};
use crate::config::WxPusherConfig;
use crate::outbox::DeliveryResult;
use serde_json::{json, Value};
use std::sync::Arc;

const TIMEOUT_SECS: u64 = 10;

pub struct WxPusher {
    app_token: String,
    uid: String,
    summary: String,
    transport: Arc<dyn Transport>,
}

impl WxPusher {
    pub fn new(app_token: impl Into<String>, uid: impl Into<String>, summary: impl Into<String>, transport: Arc<dyn Transport>) -> Self {
        Self { app_token: app_token.into(), uid: uid.into(), summary: summary.into(), transport }
    }
    pub fn from_config(cfg: &WxPusherConfig, title: &str, transport: Arc<dyn Transport>) -> Self {
        Self::new(cfg.app_token.clone(), cfg.uid.clone(), title, transport)
    }
    fn unconfigured(&self) -> bool {
        let t = self.app_token.trim();
        let u = self.uid.trim();
        t.is_empty() || u.is_empty() || t.to_ascii_lowercase().contains("replace_me") || u.to_ascii_lowercase().contains("replace_me")
    }
}

impl Channel for WxPusher {
    fn name(&self) -> &str {
        "wxpusher"
    }
    fn send(&self, msg: &Message) -> DeliveryResult {
        if self.unconfigured() {
            return DeliveryResult::permanent("WxPusher 未配置");
        }
        let payload = json!({
            "appToken": self.app_token.trim(),
            "content": msg.text,
            "summary": self.summary,
            "contentType": 1,
            "uids": [self.uid.trim()],
            "verifyPay": false,
        });
        match self.transport.post_json(WX_PUSHER_API, &payload, TIMEOUT_SECS) {
            Err(e) => DeliveryResult::retryable(format!("网络错误：{e}")),
            Ok(resp) => {
                if !(200..300).contains(&resp.status) {
                    return classify_http(resp.status, &resp.body);
                }
                match serde_json::from_str::<Value>(&resp.body) {
                    Err(_) => DeliveryResult::permanent("WxPusher 返回的不是 JSON"),
                    Ok(v) => match v.get("code").and_then(|c| c.as_i64()) {
                        Some(1000) => DeliveryResult::success(),
                        other => DeliveryResult::permanent(format!(
                            "WxPusher code={other:?}: {}",
                            v.get("msg").and_then(|m| m.as_str()).unwrap_or("")
                        )),
                    },
                }
            }
        }
    }
}
