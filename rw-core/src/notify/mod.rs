//! 通知渠道抽象：`Channel` trait + `Message` + 可注入 `Transport`（单测走 mock，不联网）。
pub mod http;
pub mod serverchan;
pub mod webhook;
pub mod wecom_bot;
pub mod wxpusher;

pub use serverchan::ServerChan;
pub use webhook::Webhook;
pub use wecom_bot::WeComBot;
pub use wxpusher::WxPusher;

use crate::config::NotifyConfig;
use crate::outbox::DeliveryResult;
use std::path::PathBuf;
use std::sync::Arc;

pub const WECOM_UPLOAD_API: &str = "https://qyapi.weixin.qq.com/cgi-bin/webhook/upload_media";
pub const WX_PUSHER_API: &str = "https://wxpusher.zjiecode.com/api/send/message";
pub const SERVER_CHAN_API: &str = "https://sctapi.ftqq.com";
/// 企业微信「文件」消息官方硬上限 20MB
pub const WECOM_MAX_UPLOAD_MB: u32 = 20;

#[derive(Debug, Clone)]
pub struct Message {
    pub text: String,
    pub image_jpeg: Option<Vec<u8>>,
    pub video_path: Option<PathBuf>,
    pub owner: Option<String>,
    pub severity: String,
    pub ts_ms: i64,
}

impl Default for Message {
    fn default() -> Self {
        Self {
            text: String::new(),
            image_jpeg: None,
            video_path: None,
            owner: None,
            severity: "event".into(),
            ts_ms: 0,
        }
    }
}

impl Message {
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: text.into(), ..Self::default() }
    }
}

/// 渠道抽象。返回 `DeliveryResult`（可重试 / 永久失败）供 outbox 决策。
pub trait Channel: Send + Sync {
    fn name(&self) -> &str;
    fn send(&self, msg: &Message) -> DeliveryResult;
}

/// 录像转码注入口（P2b 接 ffmpeg 实现）：把超限录像压到 `max_bytes` 以内。
pub trait VideoTranscoder: Send + Sync {
    fn transcode_under(&self, src: &std::path::Path, max_bytes: u64) -> Option<PathBuf>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

/// HTTP 抽象：真实实现 `http::UreqTransport`，单测用 mock 断言 URL/方法/body。
pub trait Transport: Send + Sync {
    fn post_json(&self, url: &str, body: &serde_json::Value, timeout_secs: u64) -> Result<HttpResponse, String>;
    /// application/x-www-form-urlencoded
    fn post_form(&self, url: &str, fields: &[(String, String)], timeout_secs: u64) -> Result<HttpResponse, String>;
    /// multipart/form-data，单个文件字段
    fn post_multipart(
        &self,
        url: &str,
        field: &str,
        filename: &str,
        content_type: &str,
        data: &[u8],
        timeout_secs: u64,
    ) -> Result<HttpResponse, String>;
}

/// HTTP 状态码分类：5xx/408/429 可重试；401/403（凭据失效）及其余 4xx 永久失败。
pub fn classify_http(status: u16, body: &str) -> DeliveryResult {
    if (200..300).contains(&status) {
        return DeliveryResult::success();
    }
    let snippet: String = body.chars().take(200).collect();
    let permanent = (400..500).contains(&status) && !matches!(status, 408 | 429);
    let msg = format!("HTTP {status}: {snippet}");
    if permanent { DeliveryResult::permanent(msg) } else { DeliveryResult::retryable(msg) }
}

/// 记录型渠道（`none` / `log`）：不联网，只算成功。
pub struct LogChannel {
    name: &'static str,
}
impl LogChannel {
    pub fn new(name: &'static str) -> Self {
        Self { name }
    }
}
impl Channel for LogChannel {
    fn name(&self) -> &str {
        self.name
    }
    fn send(&self, msg: &Message) -> DeliveryResult {
        eprintln!("[notify:{}] {}", self.name, msg.text);
        DeliveryResult::success()
    }
}

/// 按渠道名构建。未知渠道报错（不联网）。
pub fn build_channel(
    name: &str,
    cfg: &NotifyConfig,
    transport: Arc<dyn Transport>,
) -> Result<Box<dyn Channel>, String> {
    let lower = name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "wecom_bot" => Ok(Box::new(WeComBot::from_config(&cfg.wecom_bot, transport))),
        "webhook" => Ok(Box::new(Webhook::from_config(&cfg.webhook, transport))),
        "wxpusher" => Ok(Box::new(WxPusher::from_config(&cfg.wxpusher, &cfg.title, transport))),
        "serverchan" => Ok(Box::new(ServerChan::from_config(&cfg.serverchan, &cfg.title, transport))),
        "none" | "log" => Ok(Box::new(LogChannel::new(if lower == "log" { "log" } else { "none" }))),
        other => Err(format!("未知通知渠道: {other}")),
    }
}

/// 从通用 webhook 地址里取 `key=` 查询参数（企业微信 upload_media 用）。
pub fn webhook_key(webhook: &str) -> Option<String> {
    let q = webhook.split_once('?')?.1;
    for part in q.split('&') {
        if let Some(v) = part.strip_prefix("key=") {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// 标准 base64（无换行）。
pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 { out.push(T[((n >> 6) & 63) as usize] as char) } else { out.push('=') }
        if chunk.len() > 2 { out.push(T[(n & 63) as usize] as char) } else { out.push('=') }
    }
    out
}

/// MD5（RFC 1321），返回 32 位小写 hex。企业微信图片消息必须带 md5。
pub fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0 = 0x67452301u32;
    let mut b0 = 0xefcdab89u32;
    let mut c0 = 0x98badcfeu32;
    let mut d0 = 0x10325476u32;
    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            *w = u32::from_le_bytes([chunk[i * 4], chunk[i * 4 + 1], chunk[i * 4 + 2], chunk[i * 4 + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    let mut s = String::with_capacity(32);
    for b in out {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// 毫秒时间戳 → UTC ISO8601（`YYYY-MM-DDTHH:MM:SSZ`，不引入 chrono）。
pub fn iso8601_utc(ts_ms: i64) -> String {
    let secs = ts_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (h, mi, s) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    // Howard Hinnant civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_and_md5_match_known_vectors() {
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b""), "");
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex(b"The quick brown fox jumps over the lazy dog"), "9e107d9d372bb6826bd81d3542a419d6");
    }

    #[test]
    fn http_failure_classification_matches_brief() {
        // 4xx 非 429 → 永久失败（401/403 凭据失效不应无限重试）
        for code in [400, 401, 403, 404, 422] {
            let r = classify_http(code, "bad");
            assert!(!r.ok && !r.retryable, "HTTP {code} 应永久失败: {r:?}");
        }
        // 408 请求超时、429 限流 与 5xx → 可重试
        for code in [408, 429, 500, 502, 503] {
            let r = classify_http(code, "x");
            assert!(!r.ok && r.retryable, "HTTP {code} 应可重试: {r:?}");
        }
        assert_eq!(classify_http(200, "ok"), DeliveryResult::success());
    }

    #[test]
    fn webhook_key_and_iso_time() {
        assert_eq!(webhook_key("https://x/send?key=ABC&debug=1").as_deref(), Some("ABC"));
        assert_eq!(webhook_key("https://x/send"), None);
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601_utc(1_700_000_000_000), "2023-11-14T22:13:20Z");
    }
}
