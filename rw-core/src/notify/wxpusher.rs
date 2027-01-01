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
        let mut uids: Vec<String> = Vec::new();
        for part in self.uid.split([',', '，']) {
            let u = part.trim();
            if !u.is_empty() && !uids.iter().any(|x| x == u) {
                uids.push(u.to_string());
            }
        }
        if uids.is_empty() {
            return DeliveryResult::permanent("WxPusher UID 为空（切分后无有效接收人）");
        }
        let payload = json!({
            "appToken": self.app_token.trim(),
            "content": msg.text,
            "summary": self.summary,
            "contentType": 1,
            "uids": uids,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::HttpResponse;
    use std::sync::Mutex;

    struct MockT {
        bodies: Mutex<Vec<Value>>,
    }
    impl Transport for MockT {
        fn post_json(&self, _url: &str, body: &Value, _t: u64) -> Result<HttpResponse, String> {
            self.bodies.lock().unwrap().push(body.clone());
            Ok(HttpResponse { status: 200, body: r#"{"code":1000,"msg":"ok"}"#.into() })
        }
        fn post_form(&self, _u: &str, _f: &[(String, String)], _t: u64) -> Result<HttpResponse, String> {
            unimplemented!()
        }
        fn post_multipart(&self, _u: &str, _f: &str, _fn: &str, _ct: &str, _d: &[u8], _t: u64) -> Result<HttpResponse, String> {
            unimplemented!()
        }
    }

    #[test]
    fn wxpusher_splits_multiple_uids_trim_dedup_and_supports_fullwidth_comma() {
        let mock = Arc::new(MockT { bodies: Mutex::new(Vec::new()) });
        let ch = WxPusher::new("AT_token", " uid1, uid2 ， uid1 , ,uid3 ", "标题", mock.clone());
        let res = ch.send(&Message::text("hello"));
        assert!(res.ok, "{res:?}");
        let bodies = mock.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["uids"], json!(["uid1", "uid2", "uid3"]));
    }

    #[test]
    fn wxpusher_comma_only_uid_fails_permanent_without_http() {
        let mock = Arc::new(MockT { bodies: Mutex::new(Vec::new()) });
        let ch = WxPusher::new("AT_token", " , ， , ", "标题", mock.clone());
        let res = ch.send(&Message::text("hello"));
        assert!(!res.ok && !res.retryable, "空 UID 切分后应永久失败: {res:?}");
        assert_eq!(mock.bodies.lock().unwrap().len(), 0, "空 UID 绝不发 HTTP");
    }
}
