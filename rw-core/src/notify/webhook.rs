//! 通用 webhook：JSON POST，字段 event/kind/severity/time/text/owner/has_image/image_base64。
use super::{base64_encode, classify_http, iso8601_utc, Channel, Message, Transport};
use crate::config::WebhookConfig;
use crate::outbox::DeliveryResult;
use serde_json::json;
use std::sync::Arc;

pub struct Webhook {
    url: String,
    timeout_secs: u64,
    max_image_bytes: u64,
    transport: Arc<dyn Transport>,
}

impl Webhook {
    pub fn new(url: impl Into<String>, timeout_secs: u64, max_image_mb: f64, transport: Arc<dyn Transport>) -> Self {
        let mb = if max_image_mb.is_finite() && max_image_mb > 0.0 { max_image_mb } else { 1.0 };
        Self {
            url: url.into(),
            timeout_secs: timeout_secs.max(1),
            max_image_bytes: (mb * 1024.0 * 1024.0) as u64,
            transport,
        }
    }

    pub fn from_config(cfg: &WebhookConfig, transport: Arc<dyn Transport>) -> Self {
        Self::new(cfg.url.clone(), cfg.timeout_seconds, cfg.max_image_mb, transport)
    }

    /// 构造请求体（纯函数，便于单测/预览）。
    pub fn build_body(&self, msg: &Message) -> serde_json::Value {
        let has_image = msg
            .image_jpeg
            .as_ref()
            .map(|d| !d.is_empty() && (d.len() as u64) <= self.max_image_bytes)
            .unwrap_or(false);
        let kind = if has_image {
            "image"
        } else if msg.video_path.is_some() {
            "video"
        } else {
            "text"
        };
        json!({
            "event": "room_watch",
            "kind": kind,
            "severity": if msg.severity.is_empty() { "event" } else { msg.severity.as_str() },
            "time": iso8601_utc(msg.ts_ms),
            "text": msg.text,
            "owner": msg.owner.clone().unwrap_or_default(),
            "has_image": has_image,
            "image_base64": if has_image {
                msg.image_jpeg.as_ref().map(|d| base64_encode(d))
            } else {
                None
            },
        })
    }
}

impl Channel for Webhook {
    fn name(&self) -> &str {
        "webhook"
    }

    fn send(&self, msg: &Message) -> DeliveryResult {
        let url = self.url.trim();
        if url.is_empty() || url.to_ascii_lowercase().contains("replace_me") {
            return DeliveryResult::permanent("通用 webhook 未配置");
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return DeliveryResult::permanent("通用 webhook 必须是 http(s) URL");
        }
        let body = self.build_body(msg);
        match self.transport.post_json(url, &body, self.timeout_secs) {
            Ok(resp) => {
                if (200..300).contains(&resp.status) {
                    DeliveryResult::success()
                } else {
                    classify_http(resp.status, &resp.body)
                }
            }
            Err(e) => DeliveryResult::retryable(format!("网络错误：{e}")),
        }
    }
}
