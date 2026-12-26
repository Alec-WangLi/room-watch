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
    out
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
