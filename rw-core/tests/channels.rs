//! 通知渠道离线测试：mock Transport 断言 URL / 方法 / body，以及失败→退避路径。
use rw_core::config::{NotifyConfig, WeComVideoConfig};
use rw_core::notify::{
    base64_encode, build_channel, md5_hex, Channel, HttpResponse, Message, Transport, WeComBot, Webhook,
    WECOM_UPLOAD_API,
};
use rw_core::outbox::{DeliveryResult, Outbox, OutboxSettings};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
enum Recorded {
    Json { url: String, body: Value },
    Form { url: String, fields: Vec<(String, String)> },
    Multipart { url: String, field: String, filename: String, len: usize },
}

struct Mock {
    recorded: Mutex<Vec<Recorded>>,
    responses: Mutex<VecDeque<Result<HttpResponse, String>>>,
}

impl Mock {
    fn new(responses: Vec<Result<HttpResponse, String>>) -> Arc<Self> {
        Arc::new(Self { recorded: Mutex::new(Vec::new()), responses: Mutex::new(responses.into()) })
    }
    fn reqs(&self) -> Vec<Recorded> {
        self.recorded.lock().unwrap().clone()
    }
    fn pop(&self) -> Result<HttpResponse, String> {
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err("mock: 无预设响应".into()))
    }
}

impl Transport for Mock {
    fn post_json(&self, url: &str, body: &Value, _timeout: u64) -> Result<HttpResponse, String> {
        self.recorded.lock().unwrap().push(Recorded::Json { url: url.into(), body: body.clone() });
        self.pop()
    }
    fn post_form(&self, url: &str, fields: &[(String, String)], _timeout: u64) -> Result<HttpResponse, String> {
        self.recorded.lock().unwrap().push(Recorded::Form { url: url.into(), fields: fields.to_vec() });
        self.pop()
    }
    fn post_multipart(
        &self,
        url: &str,
        field: &str,
        filename: &str,
        _ct: &str,
        data: &[u8],
        _timeout: u64,
    ) -> Result<HttpResponse, String> {
        self.recorded.lock().unwrap().push(Recorded::Multipart {
            url: url.into(),
            field: field.into(),
            filename: filename.into(),
            len: data.len(),
        });
        self.pop()
    }
}

fn ok(body: &str) -> Result<HttpResponse, String> {
    Ok(HttpResponse { status: 200, body: body.into() })
}

fn wecom_cfg() -> NotifyConfig {
    let mut cfg = NotifyConfig::default();
    cfg.wecom_bot.webhook = "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=TESTKEY".into();
    cfg.wecom_bot.video.max_mb = 1;
    cfg
}

fn temp_file(tag: &str, bytes: usize) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rw-core-chan-{}-{}-{}.mp4", std::process::id(), tag, bytes));
    std::fs::write(&p, vec![0xABu8; bytes]).unwrap();
    p
}

#[test]
fn wecom_bot_sends_text_image_and_video_with_mock() {
    let cfg = wecom_cfg();
    let mock = Mock::new(vec![
        ok(r#"{"errcode":0,"errmsg":"ok"}"#), // image
        ok(r#"{"errcode":0,"errmsg":"ok"}"#), // text
        ok(r#"{"errcode":0,"errmsg":"ok","media_id":"MEDIA123"}"#), // upload_media
        ok(r#"{"errcode":0,"errmsg":"ok"}"#), // file
    ]);
    let ch = build_channel("wecom_bot", &cfg, mock.clone()).unwrap();
    assert_eq!(ch.name(), "wecom_bot");
    let jpeg = vec![0xFFu8, 0xD8, 0xFF, 0xE0, 1, 2, 3];
    let video = temp_file("ok", 1_000);
    let msg = Message {
        text: "陌生人进入房间（第 3 次出现）".into(),
        image_jpeg: Some(jpeg.clone()),
        video_path: Some(video.clone()),
        ts_ms: 1,
        ..Message::default()
    };
    let res = ch.send(&msg);
    assert_eq!(res, DeliveryResult::success());
    let reqs = mock.reqs();
    assert_eq!(reqs.len(), 4, "{reqs:?}");

    let webhook = "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=TESTKEY";
    match &reqs[0] {
        Recorded::Json { url, body } => {
            assert_eq!(url, webhook);
            assert_eq!(body["msgtype"], "image");
            assert_eq!(body["image"]["base64"], base64_encode(&jpeg));
            assert_eq!(body["image"]["md5"], md5_hex(&jpeg));
        }
        other => panic!("第 1 个请求应是 image json: {other:?}"),
    }
    match &reqs[1] {
        Recorded::Json { url, body } => {
            assert_eq!(url, webhook);
            assert_eq!(body["msgtype"], "text");
            assert_eq!(body["text"]["content"], msg.text);
        }
        other => panic!("第 2 个请求应是 text json: {other:?}"),
    }
    match &reqs[2] {
        Recorded::Multipart { url, field, filename, len } => {
            assert_eq!(url, &format!("{WECOM_UPLOAD_API}?key=TESTKEY&type=file"));
            assert_eq!(field, "media");
            assert_eq!(filename, video.file_name().unwrap().to_str().unwrap());
            assert_eq!(*len, 1_000);
        }
        other => panic!("第 3 个请求应是 upload_media multipart: {other:?}"),
    }
    match &reqs[3] {
        Recorded::Json { url, body } => {
            assert_eq!(url, webhook);
            assert_eq!(body["msgtype"], "file");
            assert_eq!(body["file"]["media_id"], "MEDIA123");
        }
        other => panic!("第 4 个请求应是 file 消息: {other:?}"),
    }
    let _ = std::fs::remove_file(video);
}

#[test]
fn wecom_bot_video_over_limit_degrades_to_text_only() {
    let cfg = wecom_cfg();
    let big = temp_file("big", 1_500_000); // > max_mb=1
    let mock = Mock::new(vec![ok(r#"{"errcode":0,"errmsg":"ok"}"#), ok(r#"{"errcode":0,"errmsg":"ok"}"#)]);
    let ch = build_channel("wecom_bot", &cfg, mock.clone()).unwrap();
    let msg = Message {
        text: "本人进入房间".into(),
        video_path: Some(big.clone()),
        ..Message::default()
    };
    let res = ch.send(&msg);
    // T2 契约：超限视频未推送不得伪装 delivered；说明文字送达后返回非重试终态失败（failed_permanent）。
    assert!(!res.ok && !res.retryable, "超限视频应返回非重试永久失败: {res:?}");
    let reqs = mock.reqs();
    assert_eq!(reqs.len(), 2, "应发主文字 + 未推送视频说明文字，不应 upload_media: {reqs:?}");
    match &reqs[0] {
        Recorded::Json { body, .. } => {
            assert_eq!(body["msgtype"], "text");
            assert_eq!(body["text"]["content"], "本人进入房间");
        }
        other => panic!("{other:?}"),
    }
    match &reqs[1] {
        Recorded::Json { body, .. } => {
            assert_eq!(body["msgtype"], "text");
            let note = body["text"]["content"].as_str().unwrap_or("");
            assert!(note.contains("未推送视频") && note.contains("仅本机可看"), "{note}");
        }
        other => panic!("{other:?}"),
    }
    let _ = std::fs::remove_file(big);
    // 也验证 WeComBot 直接用自定义配置可构建
    let direct = WeComBot::new("https://x?key=K", &WeComVideoConfig::default(), true, mock);
    assert_eq!(direct.name(), "wecom_bot");
}

#[test]
fn webhook_payload_shape_and_image_size_limit() {
    let mut cfg = NotifyConfig::default();
    cfg.webhook.url = "https://example.com/hook".into();
    cfg.webhook.max_image_mb = 1.0;
    let mock = Mock::new(vec![ok(""), ok("")]);
    let ch = Webhook::new(&cfg.webhook.url, 10, 1.0, mock.clone());
    let small = vec![1u8, 2, 3, 4];
    let msg = Message {
        text: "张三进入房间".into(),
        image_jpeg: Some(small.clone()),
        owner: Some("owner".into()),
        severity: "event".into(),
        ts_ms: 1_700_000_000_000,
        ..Message::default()
    };
    let res = ch.send(&msg);
    assert!(res.ok, "{res:?}");
    let reqs = mock.reqs();
    match &reqs[0] {
        Recorded::Json { url, body } => {
            assert_eq!(url, "https://example.com/hook");
            assert_eq!(body["event"], "room_watch");
            assert_eq!(body["kind"], "image");
            assert_eq!(body["severity"], "event");
            assert_eq!(body["time"], "2023-11-14T22:13:20Z");
            assert_eq!(body["text"], "张三进入房间");
            assert_eq!(body["owner"], "owner");
            assert_eq!(body["has_image"], true);
            assert_eq!(body["image_base64"], base64_encode(&small));
        }
        other => panic!("{other:?}"),
    }
    // 超过 max_image_mb → 不内联图片
    let big = Message {
        text: "大图".into(),
        image_jpeg: Some(vec![0u8; 1024 * 1024 + 1]),
        ts_ms: 1_700_000_000_000,
        ..Message::default()
    };
    let res2 = ch.send(&big);
    assert!(res2.ok, "{res2:?}");
    match &mock.reqs()[1] {
        Recorded::Json { body, .. } => {
            assert_eq!(body["has_image"], false);
            assert!(body["image_base64"].is_null(), "{body}");
            assert_eq!(body["kind"], "text");
        }
        other => panic!("{other:?}"),
    }
    // 非 http(s) URL 永久失败，不联网
    let bad = Webhook::new("ftp://x/hook", 10, 1.0, mock.clone());
    let r = bad.send(&msg);
    assert!(!r.ok && !r.retryable);
    assert_eq!(mock.reqs().len(), 2, "非法 URL 不应发出请求");
}

#[test]
fn wxpusher_and_serverchan_mock_requests_and_business_codes() {
    // WxPusher 成功
    let cfg_wx = rw_core::config::WxPusherConfig {
        app_token: "AT_TOKEN".into(),
        uid: "UID_123".into(),
        events: true,
        digest: true,
    };
    let mock = Mock::new(vec![ok(r#"{"code":1000,"msg":"ok"}"#)]);
    let ch = rw_core::notify::WxPusher::from_config(&cfg_wx, "房间有人进入", mock.clone());
    let res = ch.send(&Message::text("陌生人进入房间（第 1 次出现）"));
    assert!(res.ok, "{res:?}");
    match &mock.reqs()[0] {
        Recorded::Json { url, body } => {
            assert_eq!(url, "https://wxpusher.zjiecode.com/api/send/message");
            assert_eq!(body["appToken"], "AT_TOKEN");
            assert_eq!(body["uids"], json!(["UID_123"]));
            assert_eq!(body["contentType"], 1);
            assert_eq!(body["content"], "陌生人进入房间（第 1 次出现）");
            assert_eq!(body["summary"], "房间有人进入");
        }
        other => panic!("{other:?}"),
    }
    // WxPusher 业务码失败 → 永久失败
    let mock2 = Mock::new(vec![ok(r#"{"code":1001,"msg":"bad token"}"#)]);
    let ch2 = rw_core::notify::WxPusher::from_config(&cfg_wx, "t", mock2.clone());
    let r2 = ch2.send(&Message::text("x"));
    assert!(!r2.ok && !r2.retryable, "{r2:?}");
    assert!(r2.error.contains("code=1001") || r2.error.contains("1001"), "{}", r2.error);

    // ServerChan 成功
    let cfg_sc = rw_core::config::ServerChanConfig { sendkey: "SCT_KEY".into(), events: true, digest: true };
    let mock3 = Mock::new(vec![ok(r#"{"code":0,"message":""}"#)]);
    let ch3 = rw_core::notify::ServerChan::from_config(&cfg_sc, "房间有人进入", mock3.clone());
    let r3 = ch3.send(&Message::text("本人进入房间"));
    assert!(r3.ok, "{r3:?}");
    match &mock3.reqs()[0] {
        Recorded::Form { url, fields } => {
            assert_eq!(url, "https://sctapi.ftqq.com/SCT_KEY.send");
            let map: std::collections::HashMap<_, _> = fields.iter().cloned().collect();
            assert_eq!(map.get("title").map(|s| s.as_str()), Some("房间有人进入"));
            assert_eq!(map.get("desp").map(|s| s.as_str()), Some("本人进入房间"));
        }
        other => panic!("{other:?}"),
    }
    // 未配置 → 永久失败且不发请求
    let empty = rw_core::config::ServerChanConfig::default();
    let mock4 = Mock::new(vec![]);
    let ch4 = rw_core::notify::ServerChan::from_config(&empty, "t", mock4.clone());
    let r4 = ch4.send(&Message::text("x"));
    assert!(!r4.ok && !r4.retryable);
    assert!(mock4.reqs().is_empty());
}

#[test]
fn channel_http_failure_feeds_outbox_backoff_then_retry_and_permanent() {
    // 失败→退避路径：mock 先返回 503（可重试），后返回 400（永久失败）
    let mut cfg = wecom_cfg();
    cfg.wecom_bot.webhook = "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=TESTKEY".into();
    let mock = Mock::new(vec![
        Ok(HttpResponse { status: 503, body: "busy".into() }),
        Ok(HttpResponse { status: 400, body: "bad request".into() }),
    ]);
    let ch = build_channel("wecom_bot", &cfg, mock.clone()).unwrap();
    let ob = Outbox::open_in_memory_with_settings(OutboxSettings {
        initial_backoff_ms: 1_000,
        max_backoff_ms: 60_000,
        max_pending: 10,
    })
    .unwrap();
    let id = ob.enqueue("wecom_bot", None, r#"{"text":"本人进入房间"}"#, 10_000).unwrap().unwrap();
    let msg = Message::text("本人进入房间");

    // 第 1 次：503 → 可重试，退避 1s
    let due = ob.due(10_000, 10).unwrap();
    assert_eq!(due.len(), 1);
    let r1 = ch.send(&msg);
    let st1 = ob.mark_result(due[0].id, &r1, 10_000).unwrap();
    assert_eq!(st1.as_str(), "pending");
    let item = ob.get(id).unwrap().unwrap();
    assert_eq!(item.attempts, 1);
    assert_eq!(item.next_attempt_at, 11_000);
    assert!(ob.due(10_999, 10).unwrap().is_empty());
    assert_eq!(ob.due(11_000, 10).unwrap().len(), 1);

    // 第 2 次：400 → 永久失败终态
    let r2 = ch.send(&msg);
    assert!(!r2.ok && !r2.retryable, "{r2:?}");
    let st2 = ob.mark_result(id, &r2, 11_000).unwrap();
    assert_eq!(st2.as_str(), "failed_permanent");
    assert!(ob.due(1_000_000_000, 10).unwrap().is_empty());
    assert_eq!(ob.len_pending().unwrap(), 0);
    assert_eq!(ch.name(), "wecom_bot");
}

#[test]
fn network_error_from_transport_is_retryable() {
    let cfg = wecom_cfg();
    let mock = Mock::new(vec![Err("connection refused".into())]);
    let ch = build_channel("wecom_bot", &cfg, mock.clone()).unwrap();
    let r = ch.send(&Message::text("x"));
    assert!(!r.ok && r.retryable, "{r:?}");
}
