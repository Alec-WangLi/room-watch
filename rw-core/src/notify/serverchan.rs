//! Server酱：仅文字，form 提交 title/desp。
use super::{classify_http, Channel, Message, Transport, SERVER_CHAN_API};
use crate::config::ServerChanConfig;
use crate::outbox::DeliveryResult;
use serde_json::Value;
use std::sync::Arc;

const TIMEOUT_SECS: u64 = 10;

pub struct ServerChan {
    sendkey: String,
    title: String,
    transport: Arc<dyn Transport>,
}

impl ServerChan {
    pub fn new(sendkey: impl Into<String>, title: impl Into<String>, transport: Arc<dyn Transport>) -> Self {
        Self { sendkey: sendkey.into(), title: title.into(), transport }
    }
    pub fn from_config(cfg: &ServerChanConfig, title: &str, transport: Arc<dyn Transport>) -> Self {
        Self::new(cfg.sendkey.clone(), title, transport)
    }
    fn unconfigured(&self) -> bool {
        let k = self.sendkey.trim();
        k.is_empty() || k.to_ascii_lowercase().contains("replace_me")
    }
}

impl Channel for ServerChan {
    fn name(&self) -> &str {
        "serverchan"
    }
    fn send(&self, msg: &Message) -> DeliveryResult {
        if self.unconfigured() {
            return DeliveryResult::permanent("ServerChan 未配置");
        }
        let url = format!("{}/{}.send", SERVER_CHAN_API, self.sendkey.trim());
        let fields = vec![
            ("title".to_string(), self.title.clone()),
            ("desp".to_string(), msg.text.clone()),
        ];
        match self.transport.post_form(&url, &fields, TIMEOUT_SECS) {
            Err(e) => DeliveryResult::retryable(format!("网络错误：{e}")),
            Ok(resp) => {
                if !(200..300).contains(&resp.status) {
                    return classify_http(resp.status, &resp.body);
                }
                match serde_json::from_str::<Value>(&resp.body) {
                    Err(_) => DeliveryResult::permanent("ServerChan 返回的不是 JSON"),
                    Ok(v) => match v.get("code").and_then(|c| c.as_i64()) {
                        Some(0) => DeliveryResult::success(),
                        other => DeliveryResult::permanent(format!(
                            "ServerChan code={other:?}: {}",
                            v.get("message").and_then(|m| m.as_str()).unwrap_or("")
                        )),
                    },
                }
            }
        }
    }
}
