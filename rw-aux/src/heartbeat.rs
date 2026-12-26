//! 外部心跳（死手开关）：按间隔 GET `monitor.heartbeat_url`。
//!
//! 旧版 `roomwatch/heartbeat.py` 用 `requests.get(url, timeout)`，2xx 为成功，其余/异常
//! 只记录不抛出。这里保持一致，但把「何时该发」收敛为 [`Heartbeat::maybe_ping`] 纯状态机：
//! - URL 为空（或含 `replace_me` 占位）→ `SkippedNoUrl`，不联网；
//! - `interval_minutes <= 0` → `DisabledInterval`（旧配置注释：0 表示关闭）；
//! - 首次调用立即发（旧版 `last_at` 为空即 due）；之后到间隔才再发；
//! - 失败不 panic，返回 [`PingOutcome::Failed`]，且同样更新上次发送时间（下个间隔重试）。
//!
//! 超时取 `monitor.heartbeat_timeout_seconds`（默认 10，最小 1 秒）。
use rw_core::config::AppConfig;
use rw_core::paths::DataPaths;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct HeartbeatConfig {
    pub url: String,
    pub fail_url: String,
    pub start_url: String,
    pub interval_minutes: f64,
    pub timeout_seconds: u64,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            fail_url: String::new(),
            start_url: String::new(),
            interval_minutes: 30.0,
            timeout_seconds: 10,
        }
    }
}

pub fn clean_url(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() || t.to_ascii_lowercase().contains("replace_me") {
        String::new()
    } else {
        t.to_string()
    }
}

impl HeartbeatConfig {
    /// 从 `rw_core::AppConfig` 解析：
    /// `monitor.heartbeat_url` / `heartbeat_timeout_seconds`（强类型段），
    /// `heartbeat.interval_minutes`（透传段，缺省 30）。
    pub fn from_app_config(app: &AppConfig) -> Self {
        let interval = app
            .heartbeat
            .as_ref()
            .and_then(|h| h.get("interval_minutes"))
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_u64().map(|n| n as f64))
                    .or_else(|| v.as_i64().map(|n| n as f64))
            })
            .unwrap_or(30.0);
        Self {
            url: clean_url(&app.monitor.heartbeat_url),
            fail_url: clean_url(&app.monitor.heartbeat_fail_url),
            start_url: clean_url(&app.monitor.heartbeat_start_url),
            interval_minutes: interval,
            timeout_seconds: app.monitor.heartbeat_timeout_seconds.max(1),
        }
    }

    pub fn configured(&self) -> bool {
        !self.url.is_empty()
    }

    pub fn interval_ms(&self) -> i64 {
        (self.interval_minutes * 60_000.0).max(0.0) as i64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingOutcome {
    Sent { status: u16 },
    Failed(String),
    SkippedNoUrl,
    SkippedNotDue,
    DisabledInterval,
}

/// 一次真实 ping 的结果记录（落盘 `var/state/heartbeat_last.json`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PingRecord {
    pub ok: bool,
    pub at_ms: i64,
    pub status: Option<u16>,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

impl PingRecord {
    /// 只记录真实发出的一次 ping（Skipped* / DisabledInterval → None，不打盘）。
    pub fn from_outcome(at_ms: i64, elapsed_ms: u64, outcome: &PingOutcome) -> Option<Self> {
        match outcome {
            PingOutcome::Sent { status } => Some(Self {
                ok: true,
                at_ms,
                status: Some(*status),
                elapsed_ms,
                error: None,
            }),
            PingOutcome::Failed(e) => Some(Self {
                ok: false,
                at_ms,
                status: None,
                elapsed_ms,
                error: Some(e.clone()),
            }),
            _ => None,
        }
    }
}

pub fn heartbeat_last_path(root: &Path) -> PathBuf {
    DataPaths::new(root).state_dir().join("heartbeat_last.json")
}

/// 原子写 `heartbeat_last.json`（tmp + rename，自动创建 state_dir）。
pub fn write_ping_record(root: &Path, rec: &PingRecord) -> std::io::Result<()> {
    let path = heartbeat_last_path(root);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("tmp");
    let body = serde_json::to_string_pretty(rec)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &path)
}

/// 记一次 ping 结果：无 root 或跳过类结果 → None（不写盘 / 不覆盖上次结果）。
pub fn track_outcome(
    root: Option<&Path>,
    at_ms: i64,
    elapsed_ms: u64,
    outcome: &PingOutcome,
) -> Option<PingRecord> {
    let root = root?;
    let rec = PingRecord::from_outcome(at_ms, elapsed_ms, outcome)?;
    let _ = write_ping_record(root, &rec);
    Some(rec)
}

fn build_agent(timeout_seconds: u64) -> ureq::Agent {
    // ureq 3 默认 TLS provider 是 Rustls；本工程只开 native-tls 特性，必须显式指定，
    // 否则 https URL 会在请求时 panic（provider is Rustls but feature is not enabled）。
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .build();
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_seconds.max(1))))
        .http_status_as_error(false)
        .tls_config(tls)
        .build()
        .into()
}

/// 发一次 GET（同步）。2xx 成功；其它状态码或网络错误都归入 Err（不 panic）。
pub fn ping_once(url: &str, timeout_seconds: u64) -> Result<u16, String> {
    if url.trim().is_empty() {
        return Err("URL 为空".into());
    }
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let agent = build_agent(timeout_seconds);
        let resp = agent
            .get(url)
            .call()
            .map_err(|e| format!("心跳请求失败: {e}"))?;
        Ok::<u16, String>(resp.status().as_u16())
    }));
    let status = match res {
        Ok(r) => r?,
        Err(_) => return Err("心跳客户端内部错误（已拦截异常）".into()),
    };
    if (200..300).contains(&status) {
        Ok(status)
    } else {
        Err(format!("HTTP {status}"))
    }
}

#[derive(Debug, Default)]
pub struct Heartbeat {
    last_ping_ms: Option<i64>,
    attempts: u64,
    successes: u64,
    last_error: Option<String>,
}

impl Heartbeat {
    pub fn new() -> Self {
        Self::default()
    }

    /// 到间隔且 URL 非空时发一次心跳；返回结果供调用方记日志。
    pub fn maybe_ping(
        &mut self,
        now_ms: i64,
        url: &str,
        interval_minutes: f64,
        timeout_seconds: u64,
    ) -> PingOutcome {
        let url = clean_url(url);
        if url.is_empty() {
            return PingOutcome::SkippedNoUrl;
        }
        if !(interval_minutes > 0.0) {
            return PingOutcome::DisabledInterval;
        }
        let interval_ms = (interval_minutes * 60_000.0) as i64;
        if let Some(last) = self.last_ping_ms {
            if now_ms.saturating_sub(last) < interval_ms {
                return PingOutcome::SkippedNotDue;
            }
        }
        self.last_ping_ms = Some(now_ms);
        self.attempts += 1;
        match ping_once(&url, timeout_seconds) {
            Ok(status) => {
                self.successes += 1;
                self.last_error = None;
                PingOutcome::Sent { status }
            }
            Err(e) => {
                self.last_error = Some(e.clone());
                PingOutcome::Failed(e)
            }
        }
    }

    pub fn last_ping_ms(&self) -> Option<i64> {
        self.last_ping_ms
    }

    pub fn attempts(&self) -> u64 {
        self.attempts
    }

    pub fn successes(&self) -> u64 {
        self.successes
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{self, Receiver};
    use std::thread;
    use std::time::Instant;

    /// 本地一次性 mock HTTP 服务：收 `max_reqs` 个请求，逐个回固定状态码。
    fn spawn_mock(status_line: &'static str, max_reqs: usize) -> (String, Receiver<String>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            for _ in 0..max_reqs {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("").to_string();
                let _ = tx.send(first);
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });
        (format!("http://{addr}/ping"), rx, handle)
    }

    #[test]
    fn config_defaults_and_legacy_keys_parse() {
        let d = HeartbeatConfig::from_app_config(&AppConfig::default());
        assert_eq!(d.url, "");
        assert_eq!(d.interval_minutes, 30.0);
        assert_eq!(d.timeout_seconds, 10);
        assert!(!d.configured());

        let mut app = AppConfig::default();
        app.monitor.heartbeat_url = "https://hc-ping.com/abc".into();
        app.monitor.heartbeat_timeout_seconds = 4;
        app.heartbeat = Some(serde_yaml::from_str("interval_minutes: 5\nstale_after_seconds: 120\n").unwrap());
        let c = HeartbeatConfig::from_app_config(&app);
        assert_eq!(c.url, "https://hc-ping.com/abc");
        assert_eq!(c.interval_minutes, 5.0);
        assert_eq!(c.timeout_seconds, 4);
        assert_eq!(c.interval_ms(), 300_000);
        assert!(c.configured());

        let mut app2 = AppConfig::default();
        app2.monitor.heartbeat_url = "https://example/REPLACE_ME".into();
        assert_eq!(clean_url(&app2.monitor.heartbeat_url), "");
        assert!(!HeartbeatConfig::from_app_config(&app2).configured());
    }

    #[test]
    fn empty_url_and_zero_interval_skip_without_network() {
        let mut hb = Heartbeat::new();
        assert_eq!(hb.maybe_ping(1_000, "", 30.0, 1), PingOutcome::SkippedNoUrl);
        assert_eq!(hb.maybe_ping(1_000, "   ", 30.0, 1), PingOutcome::SkippedNoUrl);
        assert_eq!(hb.maybe_ping(1_000, "http://127.0.0.1:1/x", 0.0, 1), PingOutcome::DisabledInterval);
        assert_eq!(hb.attempts(), 0);
        assert_eq!(hb.last_ping_ms(), None);
    }

    #[test]
    fn interval_gating_sends_mock_requests_only_when_due() {
        let (url, rx, handle) = spawn_mock("200 OK", 2);
        let mut hb = Heartbeat::new();
        let t0 = 1_000_000i64;
        assert_eq!(hb.maybe_ping(t0, &url, 1.0, 3), PingOutcome::Sent { status: 200 });
        assert_eq!(hb.maybe_ping(t0 + 30_000, &url, 1.0, 3), PingOutcome::SkippedNotDue);
        assert_eq!(hb.maybe_ping(t0 + 60_000, &url, 1.0, 3), PingOutcome::Sent { status: 200 });
        let r1 = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let r2 = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        handle.join().unwrap();
        assert_eq!(r1, "GET /ping HTTP/1.1");
        assert_eq!(r2, "GET /ping HTTP/1.1");
        assert_eq!(hb.attempts(), 2);
        assert_eq!(hb.successes(), 2);
        assert!(hb.last_error().is_none());
    }

    #[test]
    fn non_2xx_and_unreachable_fail_without_panic() {
        let (url, _rx, handle) = spawn_mock("500 Internal Server Error", 1);
        let mut hb = Heartbeat::new();
        match hb.maybe_ping(10_000, &url, 1.0, 3) {
            PingOutcome::Failed(e) => assert!(e.contains("500"), "{e}"),
            other => panic!("应失败: {other:?}"),
        }
        handle.join().unwrap();
        assert_eq!(hb.attempts(), 1);
        assert_eq!(hb.successes(), 0);
        assert_eq!(hb.last_error().map(|e| e.contains("500")), Some(true));

        // 未监听端口：连接被拒，快速失败且不 panic
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut hb2 = Heartbeat::new();
        let t = Instant::now();
        let out = hb2.maybe_ping(20_000, &format!("http://127.0.0.1:{dead_port}/ping"), 1.0, 2);
        assert!(matches!(out, PingOutcome::Failed(_)), "{out:?}");
        assert!(t.elapsed() < Duration::from_secs(5));
        // 失败后同样更新上次发送时间，避免每个循环都重试
        assert_eq!(hb2.last_ping_ms(), Some(20_000));
    }

    #[test]
    fn ping_once_rejects_empty_url_and_cli_like_call() {
        assert!(ping_once("", 1).is_err());
        let (url, rx, handle) = spawn_mock("204 No Content", 1);
        assert_eq!(ping_once(&url, 3).unwrap(), 204);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "GET /ping HTTP/1.1");
        handle.join().unwrap();
    }

    #[test]
    fn heartbeat_agent_uses_native_tls_provider() {
        // 回归：https 心跳在 native-tls-only 构建下不能退回默认 Rustls provider（会 panic）。
        let agent = super::build_agent(5);
        assert_eq!(
            agent.config().tls_config().provider(),
            ureq::tls::TlsProvider::NativeTls
        );
    }

    fn tmp_root(tag: &str) -> std::path::PathBuf {
        let base = std::env::var("RW_TEST_TMP").unwrap_or_else(|_| "D:/Rust/tmp/p2c_check".to_string());
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::path::PathBuf::from(base).join(format!("hb_{}_{}_{}", tag, std::process::id(), n));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn ping_record_from_outcome_maps_sent_failed_and_skips() {
        let rec = PingRecord::from_outcome(1_000, 12, &PingOutcome::Sent { status: 204 }).unwrap();
        assert!(rec.ok);
        assert_eq!(rec.status, Some(204));
        assert_eq!(rec.at_ms, 1_000);
        assert_eq!(rec.elapsed_ms, 12);
        assert!(rec.error.is_none());

        let bad = PingRecord::from_outcome(2_000, 30, &PingOutcome::Failed("HTTP 500".into())).unwrap();
        assert!(!bad.ok);
        assert_eq!(bad.status, None);
        assert_eq!(bad.error.as_deref(), Some("HTTP 500"));

        assert!(PingRecord::from_outcome(3_000, 1, &PingOutcome::SkippedNotDue).is_none());
        assert!(PingRecord::from_outcome(3_000, 1, &PingOutcome::SkippedNoUrl).is_none());
        assert!(PingRecord::from_outcome(3_000, 1, &PingOutcome::DisabledInterval).is_none());
    }

    #[test]
    fn track_outcome_writes_heartbeat_last_only_when_root_given() {
        let sent = PingOutcome::Sent { status: 200 };
        assert!(track_outcome(None, 1_000, 5, &sent).is_none(), "无 root 不写盘");
        let root = tmp_root("rec");
        let r = track_outcome(Some(&root), 5_000, 7, &sent).unwrap();
        assert_eq!(r.at_ms, 5_000);
        let p = heartbeat_last_path(&root);
        assert_eq!(p, root.join("var").join("state").join("heartbeat_last.json"));
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["status"], 200, "{v}");
        assert_eq!(v["at_ms"], 5_000, "{v}");
        assert_eq!(v["elapsed_ms"], 7, "{v}");
        assert!(v["error"].is_null(), "{v}");

        // 失败覆盖写
        let _ = track_outcome(Some(&root), 9_000, 3, &PingOutcome::Failed("connect refused".into())).unwrap();
        let v2: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v2["ok"], false, "{v2}");
        assert_eq!(v2["at_ms"], 9_000, "{v2}");
        assert!(v2["error"].as_str().unwrap().contains("connect refused"), "{v2}");
        // 跳过类不覆盖上次结果
        assert!(track_outcome(Some(&root), 10_000, 1, &PingOutcome::SkippedNotDue).is_none());
        let v3: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v3["at_ms"], 9_000, "skipped 不应写盘: {v3}");
    }
}
