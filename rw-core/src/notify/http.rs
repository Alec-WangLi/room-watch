//! 真实 HTTP 实现（ureq 3 + 平台 TLS）：只有 CLI `--send` 会走到这里。
//!
//! 注意：ureq 3 的默认 TLS provider 是 Rustls；本工程只启用了 `native-tls` 特性，
//! 若不显式把 provider 设成 `NativeTls`，任何 https 请求都会 panic
//! （`uri scheme is https, provider is Rustls but feature is not enabled`）。
//! 这里统一在 agent 构造时指定 provider，并用 [`UreqTransport::guard`] 兜底拦截 panic。
use super::{HttpResponse, Transport};
use std::time::Duration;
use ureq::tls::{TlsConfig, TlsProvider};

pub struct UreqTransport;

impl UreqTransport {
    pub fn new() -> Self {
        Self
    }

    fn tls_config() -> TlsConfig {
        TlsConfig::builder().provider(TlsProvider::NativeTls).build()
    }

    fn agent(timeout_secs: u64) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(timeout_secs.max(1))))
            .http_status_as_error(false)
            .tls_config(Self::tls_config())
            .build()
            .into()
    }

    /// 把传输层偶发的 panic（如 TLS provider 配置错误）转成普通错误，避免把调用方进程带崩。
    fn guard<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(r) => r,
            Err(_) => Err("HTTP 客户端内部错误（已拦截异常，不影响监控继续运行）".to_string()),
        }
    }

    fn finish(mut resp: ureq::http::Response<ureq::Body>) -> Result<HttpResponse, String> {
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().map_err(|e| format!("read body: {e}"))?;
        Ok(HttpResponse { status, body })
    }
}

impl Default for UreqTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl Transport for UreqTransport {
    fn post_json(&self, url: &str, body: &serde_json::Value, timeout_secs: u64) -> Result<HttpResponse, String> {
        Self::guard(|| {
            let agent = Self::agent(timeout_secs);
            let resp = agent
                .post(url)
                .header("Content-Type", "application/json")
                .send_json(body)
                .map_err(|e| format!("{e}"))?;
            Self::finish(resp)
        })
    }

    fn post_form(&self, url: &str, fields: &[(String, String)], timeout_secs: u64) -> Result<HttpResponse, String> {
        Self::guard(|| {
            let agent = Self::agent(timeout_secs);
            let body = form_encode(fields);
            let resp = agent
                .post(url)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .send(body)
                .map_err(|e| format!("{e}"))?;
            Self::finish(resp)
        })
    }

    fn post_multipart(
        &self,
        url: &str,
        field: &str,
        filename: &str,
        content_type: &str,
        data: &[u8],
        timeout_secs: u64,
    ) -> Result<HttpResponse, String> {
        Self::guard(|| {
            let agent = Self::agent(timeout_secs);
            let boundary = format!("----rwcoreboundary{:016x}", (data.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x1234_5678);
            let mut body: Vec<u8> = Vec::with_capacity(data.len() + 256);
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(data);
            body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
            let resp = agent
                .post(url)
                .header("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
                .send(body)
                .map_err(|e| format!("{e}"))?;
            Self::finish(resp)
        })
    }
}

/// x-www-form-urlencoded 编码（RFC 3986 unreserved 之外全部百分号编码）。
pub fn form_encode(fields: &[(String, String)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in fields.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode(k));
        out.push('=');
        out.push_str(&percent_encode(v));
    }
    out
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(*b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{form_encode, UreqTransport};
    use ureq::tls::TlsProvider;

    #[test]
    fn form_encode_escapes_reserved() {
        let out = form_encode(&[
            ("title".into(), "房间 有人".into()),
            ("desp".into(), "a&b=c".into()),
        ]);
        assert_eq!(out, "title=%E6%88%BF%E9%97%B4%20%E6%9C%89%E4%BA%BA&desp=a%26b%3Dc");
    }

    #[test]
    fn ureq_agent_uses_native_tls_provider() {
        // 回归：只用 native-tls 特性时若 provider 仍是默认 Rustls，https 请求会直接 panic。
        let agent = UreqTransport::agent(5);
        assert_eq!(agent.config().tls_config().provider(), TlsProvider::NativeTls);
    }
}
