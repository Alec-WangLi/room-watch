//! 企业微信群机器人：文字 / 图片（base64+md5）/ 录像（upload_media 换 media_id → file）。
use super::{
    base64_encode, classify_http, md5_hex, webhook_key, Channel, HttpResponse, Message, Transport,
    VideoTranscoder, WECOM_MAX_UPLOAD_MB, WECOM_UPLOAD_API,
};
use crate::config::{WeComBotConfig, WeComVideoConfig};
use crate::outbox::DeliveryResult;
use serde_json::{json, Value};
use std::sync::Arc;

const SEND_TIMEOUT_SECS: u64 = 10;
const UPLOAD_TIMEOUT_SECS: u64 = 90;

pub struct WeComBot {
    webhook: String,
    send_video: bool,
    video_max_bytes: u64,
    max_mb: u32,
    transport: Arc<dyn Transport>,
    transcoder: Option<Arc<dyn VideoTranscoder>>,
}

impl WeComBot {
    pub fn new(webhook: impl Into<String>, video: &WeComVideoConfig, send_video: bool, transport: Arc<dyn Transport>) -> Self {
        let max_mb = video.max_mb.clamp(1, WECOM_MAX_UPLOAD_MB);
        Self {
            webhook: webhook.into(),
            send_video,
            video_max_bytes: max_mb as u64 * 1024 * 1024,
            max_mb,
            transport,
            transcoder: None,
        }
    }

    pub fn from_config(cfg: &WeComBotConfig, transport: Arc<dyn Transport>) -> Self {
        Self::new(cfg.webhook.clone(), &cfg.video, cfg.send_video, transport)
    }

    /// 注入转码器（P2b 接 ffmpeg）：超限录像先压到 `max_mb` 以内再上传；
    /// 未注入或压缩失败 → 降级只发文字。
    pub fn with_transcoder(mut self, t: Arc<dyn VideoTranscoder>) -> Self {
        self.transcoder = Some(t);
        self
    }

    fn placeholder(&self) -> bool {
        let w = self.webhook.trim();
        w.is_empty() || w.to_ascii_uppercase().contains("REPLACE")
    }

    /// POST 一条 JSON 到 webhook 并解析企业微信 errcode。
    fn post_wecom(&self, payload: &Value) -> DeliveryResult {
        let resp = match self.transport.post_json(self.webhook.trim(), payload, SEND_TIMEOUT_SECS) {
            Ok(r) => r,
            Err(e) => return DeliveryResult::retryable(format!("网络错误：{e}")),
        };
        if let Err(res) = map_status(&resp) {
            return res;
        }
        match errcode_of(&resp.body) {
            Err(e) => DeliveryResult::permanent(e),
            Ok(0) => DeliveryResult::success(),
            Ok(code) if code == -1 || code == 45009 => DeliveryResult::retryable(format!("企业微信 errcode {code}")),
            Ok(code) => DeliveryResult::permanent(format!("企业微信 errcode {code}: {}", errmsg_of(&resp.body))),
        }
    }

    fn send_text(&self, text: &str) -> DeliveryResult {
        self.post_wecom(&json!({"msgtype": "text", "text": {"content": text}}))
    }

    fn send_image(&self, jpeg: &[u8]) -> DeliveryResult {
        let payload = json!({
            "msgtype": "image",
            "image": {"base64": base64_encode(jpeg), "md5": md5_hex(jpeg)},
        });
        self.post_wecom(&payload)
    }

    /// 录像：体积检查 →（可选转码）→ upload_media 拿 media_id → file 消息。
    /// `text_sent` 表示主文字已发出：超限降级时直接算成功（只发文字，不再补发说明）。
    fn send_video(&self, path: &std::path::Path, text_sent: bool) -> DeliveryResult {
        let meta = match std::fs::metadata(path) {
            Ok(m) if m.is_file() => m,
            _ => return DeliveryResult::permanent(format!("录像不存在：{}", path.display())),
        };
        let mut send_path = path.to_path_buf();
        if meta.len() > self.video_max_bytes {
            let transcoded = self.transcoder.as_ref().and_then(|t| t.transcode_under(path, self.video_max_bytes));
            match transcoded {
                Some(p) => {
                    let ok_size = std::fs::metadata(&p).map(|m| m.len() <= self.video_max_bytes).unwrap_or(false);
                    if !ok_size {
                        return self.degrade_video_only(path, text_sent);
                    }
                    send_path = p;
                }
                None => return self.degrade_video_only(path, text_sent),
            }
        }
        let Some(key) = webhook_key(self.webhook.trim()) else {
            return DeliveryResult::permanent("企业微信 webhook 缺少 key，无法上传录像");
        };
        let data = match std::fs::read(&send_path) {
            Ok(d) => d,
            Err(e) => return DeliveryResult::permanent(format!("读录像失败：{e}")),
        };
        let filename = send_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("video.mp4")
            .to_string();
        let upload_url = format!("{WECOM_UPLOAD_API}?key={key}&type=file");
        let resp = match self.transport.post_multipart(
            &upload_url,
            "media",
            &filename,
            "application/octet-stream",
            &data,
            UPLOAD_TIMEOUT_SECS,
        ) {
            Ok(r) => r,
            Err(e) => return DeliveryResult::retryable(format!("上传录像网络错误：{e}")),
        };
        if let Err(res) = map_status(&resp) {
            return res;
        }
        let parsed: Result<Value, _> = serde_json::from_str(&resp.body);
        let data_v = match parsed {
            Ok(v) => v,
            Err(_) => return DeliveryResult::permanent("上传录像返回的不是 JSON"),
        };
        match data_v.get("errcode").and_then(|v| v.as_i64()) {
            Some(0) => {}
            Some(code @ (-1 | 45009)) => return DeliveryResult::retryable(format!("上传录像 errcode {code}")),
            Some(code) => return DeliveryResult::permanent(format!("上传录像被拒 errcode {code}: {:?}", data_v.get("errmsg"))),
            None => return DeliveryResult::permanent("上传录像返回缺少 errcode"),
        }
        let Some(media_id) = data_v.get("media_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            return DeliveryResult::permanent("上传录像未返回 media_id");
        };
        // 消费掉返回的 media_id；file 消息
        self.post_wecom(&json!({"msgtype": "file", "file": {"media_id": media_id}}))
    }

    /// 超限降级：主文字已在前面发出 → 视为成功（只发文字）。
    /// 若这条消息原本只有视频没有文字，则补发一条说明文字。
    fn degrade_video_only(&self, path: &std::path::Path, text_sent: bool) -> DeliveryResult {
        if text_sent {
            return DeliveryResult::success();
        }
        let note = format!(
            "录像超过 {} MB 上限，未推送视频，仅本机可看：{}",
            self.max_mb,
            path.display()
        );
        self.send_text(&note)
    }
}

fn map_status(resp: &HttpResponse) -> Result<(), DeliveryResult> {
    if (200..300).contains(&resp.status) {
        Ok(())
    } else {
        Err(classify_http(resp.status, &resp.body))
    }
}

fn errcode_of(body: &str) -> Result<i64, String> {
    let v: Value = serde_json::from_str(body).map_err(|_| "企业微信返回的不是 JSON".to_string())?;
    v.get("errcode")
        .and_then(|c| c.as_i64())
        .ok_or_else(|| "企业微信返回缺少 errcode".to_string())
}

fn errmsg_of(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("errmsg").and_then(|m| m.as_str()).map(|s| s.to_string()))
        .unwrap_or_default()
}

impl Channel for WeComBot {
    fn name(&self) -> &str {
        "wecom_bot"
    }

    fn send(&self, msg: &Message) -> DeliveryResult {
        if self.placeholder() {
            return DeliveryResult::permanent("企业微信 webhook 未配置");
        }
        let mut results: Vec<DeliveryResult> = Vec::new();
        // 1) 图片（先图后文，与旧版一致）
        if let Some(img) = &msg.image_jpeg {
            if !img.is_empty() {
                results.push(self.send_image(img));
            }
        }
        // 2) 文字（始终发送，即使图片失败）
        if !msg.text.trim().is_empty() {
            results.push(self.send_text(&msg.text));
        }
        // 3) 录像（可选）
        if let Some(vp) = &msg.video_path {
            if self.send_video {
                let text_sent = !msg.text.trim().is_empty();
                results.push(self.send_video(vp, text_sent));
            }
        }
        // 汇总：任一失败返回第一个失败（保留可重试标记）
        if let Some(fail) = results.iter().find(|r| !r.ok) {
            return fail.clone();
        }
        DeliveryResult::success()
    }
}
