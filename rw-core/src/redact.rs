//! 凭据打码：日志 / 错误 / `config show` 输出中不得出现明文凭据。
use crate::config::AppConfig;
use serde_yaml::Value;

pub const MASK: &str = "***";

/// 企业微信 webhook：保留到 `key=`，其后（到下一个 `&` 或结尾）替换为 `***`。
pub fn redact_wecom_webhook(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(idx) = trimmed.find("key=") {
        let start = idx + 4;
        let end = trimmed[start..].find('&').map(|i| start + i).unwrap_or(trimmed.len());
        return format!("{}{}{}", &trimmed[..start], MASK, &trimmed[end..]);
    }
    // 认不出结构时整体打码
    MASK.to_string()
}

pub fn mask_secret(s: &str) -> String {
    if s.trim().is_empty() { String::new() } else { MASK.to_string() }
}

/// 整体隐藏非空秘密值（如 monitor.heartbeat_url 路径中的私有 UUID）。
pub fn mask_secret_value(v: &str) -> String {
    if v.is_empty() { String::new() } else { MASK.to_string() }
}

const SENSITIVE_QUERY_KEYS: [&str; 11] = [
    "token", "key", "secret", "password", "passwd", "pwd", "auth", "sendkey", "sign", "credential",
    "access_token",
];

fn is_sensitive_query_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_QUERY_KEYS.iter().any(|needle| lower.contains(needle))
}

fn redact_query(query: &str) -> String {
    query
        .split('&')
        .map(|pair| {
            let key = pair.split_once('=').map(|(k, _)| k).unwrap_or(pair);
            if is_sensitive_query_key(key) {
                format!("{key}={MASK}")
            } else {
                pair.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// 脱敏 URL 的 userinfo、敏感 query 参数，以及 Server酱路径中的 sendkey。
/// 纯字符串处理，无正则依赖；畸形或非标准输入不 panic。
pub fn redact_url(url: &str) -> String {
    if url.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(url.len());
    if let Some(scheme_pos) = url.find("://") {
        out.push_str(&url[..scheme_pos + 3]);
        let after_scheme = &url[scheme_pos + 3..];
        let auth_len = after_scheme
            .find(|c: char| c == '/' || c == '?' || c == '#')
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..auth_len];
        let host_part = match authority.rfind('@') {
            Some(at) => {
                let userinfo = &authority[..at];
                match userinfo.split_once(':') {
                    Some((user, _)) => {
                        out.push_str(user);
                        out.push(':');
                        out.push_str(MASK);
                    }
                    None => out.push_str(MASK),
                }
                out.push('@');
                &authority[at + 1..]
            }
            None => authority,
        };
        out.push_str(host_part);
        let mut tail = &after_scheme[auth_len..];
        if host_part.to_ascii_lowercase().contains("sctapi.ftqq.com") {
            if let Some(after_slash) = tail.strip_prefix('/') {
                let seg_len = after_slash
                    .find(|c: char| c == '/' || c == '?' || c == '#')
                    .unwrap_or(after_slash.len());
                let first_seg = &after_slash[..seg_len];
                if !first_seg.is_empty() {
                    out.push('/');
                    match first_seg.find(".send") {
                        Some(dot) => {
                            out.push_str(MASK);
                            out.push_str(&first_seg[dot..]);
                        }
                        None => out.push_str(MASK),
                    }
                    tail = &after_slash[seg_len..];
                }
            }
        }
        out.push_str(tail);
    } else {
        out.push_str(url);
    }

    if let Some(q_pos) = out.find('?') {
        let q_end = out[q_pos + 1..]
            .find('#')
            .map(|rel| q_pos + 1 + rel)
            .unwrap_or(out.len());
        let masked_q = redact_query(&out[q_pos + 1..q_end]);
        let mut combined = String::with_capacity(out.len());
        combined.push_str(&out[..q_pos + 1]);
        combined.push_str(&masked_q);
        combined.push_str(&out[q_end..]);
        out = combined;
    }
    out
}

/// 无配置上下文的自由文本 URL 脱敏（供 Logger / outbox 使用）。
/// 识别 http/https/rtsp/rtsps URL，遇到空白或 `"` `'` `<` `>` `)` `]` 终止，保留外围括号。
pub fn redact_text_urls(text: &str) -> String {
    const SCHEMES: [&str; 4] = ["http://", "https://", "rtsp://", "rtsps://"];
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while cursor < text.len() {
        let rest_lower = &lower[cursor..];
        let mut start: Option<usize> = None;
        for scheme in SCHEMES {
            if let Some(rel) = rest_lower.find(scheme) {
                let pos = cursor + rel;
                if start.map_or(true, |prev| pos < prev) {
                    start = Some(pos);
                }
            }
        }
        let Some(url_start) = start else {
            out.push_str(&text[cursor..]);
            break;
        };
        out.push_str(&text[cursor..url_start]);
        let candidate = &text[url_start..];
        let url_len = candidate
            .char_indices()
            .find(|(_, c)| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']')
            })
            .map(|(idx, _)| idx)
            .unwrap_or(candidate.len());
        out.push_str(&redact_url(&candidate[..url_len]));
        cursor = url_start + url_len;
    }
    out
}

fn set_if_mapping(root: &mut Value, path: &[&str], f: impl Fn(&str) -> String) {
    let mut cur = root;
    for seg in &path[..path.len() - 1] {
        match cur.as_mapping_mut().and_then(|m| m.get_mut(Value::String((*seg).to_string()))) {
            Some(next) => cur = next,
            None => return,
        }
    }
    let last = path[path.len() - 1];
    if let Some(map) = cur.as_mapping_mut() {
        let key = Value::String(last.to_string());
        if let Some(v) = map.get(&key).and_then(|v| v.as_str()).map(|s| f(s)) {
            map.insert(key, Value::String(v));
        }
    }
}

/// 对任意配置 YAML 值打码（返回新值，不改原值）。
pub fn redact_yaml_value(v: &Value) -> Value {
    let mut out = v.clone();
    set_if_mapping(&mut out, &["notify", "wecom_bot", "webhook"], redact_wecom_webhook);
    set_if_mapping(&mut out, &["notify", "wxpusher", "app_token"], mask_secret);
    set_if_mapping(&mut out, &["notify", "wxpusher", "uid"], mask_secret);
    set_if_mapping(&mut out, &["notify", "serverchan", "sendkey"], mask_secret);
    set_if_mapping(&mut out, &["gallery", "token"], mask_secret);
    set_if_mapping(&mut out, &["camera", "source"], redact_url);
    set_if_mapping(&mut out, &["notify", "webhook", "url"], redact_url);
    set_if_mapping(&mut out, &["monitor", "heartbeat_url"], mask_secret_value);
    set_if_mapping(&mut out, &["monitor", "heartbeat_fail_url"], mask_secret_value);
    set_if_mapping(&mut out, &["monitor", "heartbeat_start_url"], mask_secret_value);
    out
}

/// 已加载配置 → 打码后的 YAML 值（`config show` 用）。
pub fn redact_config(cfg: &AppConfig) -> Result<Value, String> {
    let v = serde_yaml::to_value(cfg).map_err(|e| format!("serialize config: {e}"))?;
    Ok(redact_yaml_value(&v))
}

/// 在自由文本（日志/错误）里把配置中的明文凭据替换成 `***`。
pub fn redact_text(text: &str, cfg: &AppConfig) -> String {
    let mut out = text.to_string();
    let webhook = cfg.notify.wecom_bot.webhook.trim();
    if !webhook.is_empty() {
        out = out.replace(webhook, &redact_wecom_webhook(webhook));
        if let Some(idx) = webhook.find("key=") {
            let key = webhook[idx + 4..].split('&').next().unwrap_or("");
            if key.len() >= 4 {
                out = out.replace(key, MASK);
            }
        }
    }
    for secret in [
        cfg.notify.wxpusher.app_token.as_str(),
        cfg.notify.wxpusher.uid.as_str(),
        cfg.notify.serverchan.sendkey.as_str(),
        cfg.gallery.token.as_str(),
    ] {
        let s = secret.trim();
        if !s.is_empty() && s != MASK {
            out = out.replace(s, MASK);
        }
    }
    redact_text_urls(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;

    fn sample_cfg() -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.notify.wecom_bot.webhook =
            "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=WECOM-SECRET-123".into();
        cfg.notify.wxpusher.app_token = "AT_WX_SECRET_999".into();
        cfg.notify.wxpusher.uid = "UID_WX_SECRET_888".into();
        cfg.notify.serverchan.sendkey = "SCT_SC_SECRET_777".into();
        cfg.gallery.token = "GALLERY-SECRET-666".into();
        cfg
    }

    #[test]
    fn redact_masks_all_credentials_in_config_show_output() {
        let cfg = sample_cfg();
        let red = redact_config(&cfg).unwrap();
        let dumped = serde_yaml::to_string(&red).unwrap();
        for secret in [
            "WECOM-SECRET-123",
            "AT_WX_SECRET_999",
            "UID_WX_SECRET_888",
            "SCT_SC_SECRET_777",
            "GALLERY-SECRET-666",
        ] {
            assert!(!dumped.contains(secret), "明文凭据泄漏: {secret}\n{dumped}");
        }
        assert!(dumped.contains("key=***"), "{dumped}");
        assert!(dumped.contains("https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=***"), "{dumped}");
        // 非凭据字段保留
        assert_eq!(red["gallery"]["port"].as_i64(), Some(8765));
    }

    #[test]
    fn t3s_redact_url_masks_userinfo_query_and_non_urls() {
        let input = "rtsp://alice:SuperSecret123@192.168.1.5:554/ch1?token=abc123&profile=hd";
        let out = redact_url(input);
        assert!(!out.contains("SuperSecret123") && !out.contains("abc123"), "{out}");
        assert!(out.contains("rtsp://alice:***@192.168.1.5:554"), "{out}");
        assert!(out.contains("profile=hd") && out.contains("token=***"), "{out}");

        let wrapped = format!("error sending request for url ({input})");
        let rt = redact_text(&wrapped, &AppConfig::default());
        assert!(!rt.contains("SuperSecret123") && !rt.contains("abc123"), "{rt}");
        assert!(rt.ends_with(')') && rt.contains("(rtsp://alice:***@"), "{rt}");

        assert_eq!(redact_url("rtsp://TOKENONLY@host/live"), "rtsp://***@host/live");
        assert_eq!(redact_url("device:0"), "device:0");
        assert_eq!(redact_url(""), "");
        assert_eq!(redact_url("hook?secret=abc&foo=bar"), "hook?secret=***&foo=bar");
        assert_eq!(mask_secret_value("private-uuid"), "***");
        assert_eq!(mask_secret_value(""), "");
    }

    #[test]
    fn t3s_redact_text_masks_serverchan_sendkey_urls() {
        let a = redact_text("https://sctapi.ftqq.com/SCT_supersecret_key.send", &AppConfig::default());
        assert!(!a.contains("SCT_supersecret_key") && a.contains("https://sctapi.ftqq.com/***.send"), "{a}");
        let b = redact_text("request https://sctapi.ftqq.com/KEY123.send failed", &AppConfig::default());
        assert!(!b.contains("KEY123") && b == "request https://sctapi.ftqq.com/***.send failed", "{b}");
    }

    #[test]
    fn t3s_redact_yaml_masks_nested_camera_webhook_heartbeat() {
        let y: Value = serde_yaml::from_str(
r#"camera:
  source: 'rtsp://camuser:CamPass999@192.168.1.9:554/ch?token=CamTok888&profile=hd'
notify:
  webhook:
    url: 'https://hook.example.com/cb?token=HookTok777&foo=bar'
monitor:
  heartbeat_url: 'https://hc-ping.com/private-uuid-value'
"#,
        ).unwrap();
        let red = redact_yaml_value(&y);
        let dump = serde_yaml::to_string(&red).unwrap();
        for secret in ["CamPass999", "CamTok888", "HookTok777", "private-uuid-value"] {
            assert!(!dump.contains(secret), "leaked {secret}: {dump}");
        }
        assert_eq!(red["camera"]["source"].as_str(), Some("rtsp://camuser:***@192.168.1.9:554/ch?token=***&profile=hd"));
        assert_eq!(red["notify"]["webhook"]["url"].as_str(), Some("https://hook.example.com/cb?token=***&foo=bar"));
        assert_eq!(red["monitor"]["heartbeat_url"].as_str(), Some("***"));
        let dev: Value = serde_yaml::from_str(r#"camera:
  source: 'device:0'
"#).unwrap();
        assert_eq!(redact_yaml_value(&dev)["camera"]["source"].as_str(), Some("device:0"));
        assert_eq!(redact_url("https://h/x?token&apiKey=K9#frag"), "https://h/x?token=***&apiKey=***#frag");
    }

    #[test]
    fn t3s_fix1_redact_config_appconfig_end_to_end_and_heartbeat_variants() {
        let mut cfg = AppConfig::default();
        cfg.camera = Some(serde_yaml::from_str(r#"source: 'rtsp://camuser:CamCfgPass99@h/ch?token=CamCfgTok88&x=1'"#).unwrap());
        cfg.notify.webhook.url = "https://whuser:WhCfgPass77@hook.example.com/cb?token=WhCfgTok66&foo=bar".into();
        cfg.monitor.heartbeat_url = "https://hc-ping.com/HEART_UUID_SECRET".into();
        cfg.monitor.heartbeat_fail_url = "https://hc-ping.com/FAIL_UUID_SECRET/fail".into();
        cfg.monitor.heartbeat_start_url = "https://hc-ping.com/START_UUID_SECRET/start".into();

        let red = redact_config(&cfg).unwrap();
        let yml = serde_yaml::to_string(&red).unwrap();
        let js = serde_json::to_string(&serde_json::to_value(&red).unwrap()).unwrap();
        for secret in ["CamCfgPass99", "CamCfgTok88", "WhCfgPass77", "WhCfgTok66", "HEART_UUID_SECRET", "FAIL_UUID_SECRET", "START_UUID_SECRET"] {
            assert!(!yml.contains(secret), "YAML leaked {secret}: {yml}");
            assert!(!js.contains(secret), "JSON leaked {secret}: {js}");
        }
        assert_eq!(red["camera"]["source"].as_str(), Some("rtsp://camuser:***@h/ch?token=***&x=1"));
        assert_eq!(red["notify"]["webhook"]["url"].as_str(), Some("https://whuser:***@hook.example.com/cb?token=***&foo=bar"));
        assert_eq!(red["monitor"]["heartbeat_url"].as_str(), Some("***"));
        assert_eq!(red["monitor"]["heartbeat_fail_url"].as_str(), Some("***"));
        assert_eq!(red["monitor"]["heartbeat_start_url"].as_str(), Some("***"));

        let default_red = redact_config(&AppConfig::default()).unwrap();
        assert_eq!(default_red["monitor"]["heartbeat_fail_url"].as_str(), Some(""));
        assert_eq!(default_red["monitor"]["heartbeat_start_url"].as_str(), Some(""));
    }

    #[test]
    fn redact_text_scrubs_known_secrets_in_log_lines() {
        let cfg = sample_cfg();
        let line = "POST https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=WECOM-SECRET-123 failed; token=GALLERY-SECRET-666 wx=AT_WX_SECRET_999";
        let out = redact_text(line, &cfg);
        for secret in ["WECOM-SECRET-123", "GALLERY-SECRET-666", "AT_WX_SECRET_999"] {
            assert!(!out.contains(secret), "未打码: {secret} -> {out}");
        }
        assert!(out.contains("key=***"), "{out}");
        assert!(redact_wecom_webhook("https://example.com/hook?key=abc&x=1") == "https://example.com/hook?key=***&x=1");
        assert_eq!(redact_wecom_webhook(""), "");
    }
}
