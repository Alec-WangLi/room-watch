//! 人物专属语音规则的纯逻辑与 `config.local.yaml` 读写。
//! 注：rw-app 未依赖 rw-aux 且本批禁止改 Cargo.toml，故此处实现与
//! `rw-aux/src/voice.rs` 完全同语义的纯函数版本，供 IPC 预览与规则迁移使用。
use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_yaml::{Mapping, Number, Value};

use rw_core::config::update_local_config;
use rw_core::{load_config_with_root, AppConfig};

pub const DEFAULT_VOICE_TEXT: &str = "您已进入监控区域，请注意";

pub fn normalize_kind(kind: &str) -> String {
    match kind.trim() {
        "owner_enter" | "owner" => "owner".to_string(),
        "known_enter" | "known" => "known".to_string(),
        "family_enter" | "family" => "family".to_string(),
        "guest_enter" | "guest" => "guest".to_string(),
        "stranger_enter" | "stranger" => "stranger".to_string(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct VoiceRule {
    pub name: Option<String>,
    pub kind: Option<String>,
    pub cluster_id: Option<i64>,
    pub text: String,
    pub cooldown_seconds: Option<u64>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct VoiceRuleSet {
    pub enabled: bool,
    pub text: String,
    pub cooldown_seconds: f64,
    pub rules: Vec<VoiceRule>,
}

fn yf(v: &Value, key: &str, default: f64) -> f64 {
    v.get(key)
        .and_then(|x| x.as_f64().or_else(|| x.as_u64().map(|n| n as f64)))
        .unwrap_or(default)
}

fn map_get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_mapping()?.get(Value::String(key.to_string()))
}

fn opt_str_field(m: &Mapping, key: &str) -> Result<Option<String>, ()> {
    match m.get(Value::String(key.to_string())) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| {
                let t = s.trim();
                if t.is_empty() { None } else { Some(t.to_string()) }
            })
            .ok_or(()),
    }
}

pub fn parse_rule(v: &Value) -> Option<VoiceRule> {
    let m = v.as_mapping()?;
    let name = opt_str_field(m, "name").ok()?;
    let raw_kind = match map_get(v, "kind") {
        None | Some(Value::Null) => None,
        Some(x) => Some(x.as_str()?.trim().to_string()),
    };
    let kind = match raw_kind.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => {
            let n = normalize_kind(s);
            if matches!(n.as_str(), "owner" | "family" | "guest" | "known" | "stranger") { Some(n) } else { return None }
        }
        None => None,
    };
    let cluster_id = match map_get(v, "cluster_id") {
        None | Some(Value::Null) => None,
        Some(x) => Some(x.as_i64()?),
    };
    let text = match map_get(v, "text") {
        None | Some(Value::Null) => String::new(),
        Some(x) => x.as_str()?.to_string(),
    };
    let cooldown_seconds = match map_get(v, "cooldown_seconds") {
        None | Some(Value::Null) => None,
        Some(x) => {
            if let Some(u) = x.as_u64() {
                Some(u.min(3600))
            } else if let Some(f) = x.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
                Some((f.round() as u64).min(3600))
            } else {
                return None;
            }
        }
    };
    let enabled = match map_get(v, "enabled") {
        None | Some(Value::Null) => None,
        Some(x) => Some(x.as_bool()?),
    };
    Some(VoiceRule { name, kind, cluster_id, text, cooldown_seconds, enabled })
}

impl VoiceRuleSet {
    pub fn from_app_config(app: &AppConfig) -> Self {
        Self::from_voice_value(app.voice.as_ref())
    }

    pub fn from_voice_value(v: Option<&Value>) -> Self {
        let Some(v) = v else {
            return Self {
                enabled: true,
                text: DEFAULT_VOICE_TEXT.to_string(),
                cooldown_seconds: 60.0,
                rules: Vec::new(),
            };
        };
        let enabled = v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true);
        let text = v
            .get("text")
            .and_then(|x| x.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_VOICE_TEXT)
            .to_string();
        let cooldown_seconds = yf(v, "cooldown_seconds", 60.0).max(0.0);
        let rules = v
            .get("rules")
            .and_then(|r| r.as_sequence())
            .map(|seq| seq.iter().filter_map(parse_rule).collect())
            .unwrap_or_default();
        Self { enabled, text, cooldown_seconds, rules }
    }
}

pub struct VoiceIdentity<'a> {
    pub kind: &'a str,
    pub name: Option<&'a str>,
    pub cluster_id: Option<i64>,
    pub hits: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceDecision {
    pub enabled: bool,
    pub text: String,
    pub dedup_key: String,
    pub cooldown_seconds: u64,
}

fn rule_name(r: &VoiceRule) -> Option<&str> {
    r.name.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn rule_kind(r: &VoiceRule) -> Option<String> {
    r.kind.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(normalize_kind)
}

pub fn voice_rule_match_score(r: &VoiceRule, id: &VoiceIdentity) -> Option<i32> {
    let rn = rule_name(r);
    let rk = rule_kind(r);
    if rn.is_none() && rk.is_none() && r.cluster_id.is_none() {
        return None;
    }
    let id_kind = normalize_kind(id.kind);
    if let Some(rcid) = r.cluster_id {
        if id.cluster_id != Some(rcid) {
            return None;
        }
        if let Some(n) = rn {
            if id.name.map(str::trim) != Some(n) {
                return None;
            }
        }
        if let Some(k) = rk.as_deref() {
            if id_kind != k {
                return None;
            }
        }
        return Some(if rn.is_some() { 100 } else { 90 });
    }
    if let Some(n) = rn {
        if id.name.map(str::trim) != Some(n) {
            return None;
        }
        if let Some(k) = rk.as_deref() {
            return if id_kind == k { Some(80) } else { None };
        }
        return Some(70);
    }
    if let Some(k) = rk.as_deref() {
        return if id_kind == k { Some(40) } else { None };
    }
    None
}

fn render_text(template: &str, id: &VoiceIdentity, norm_kind: &str) -> String {
    let name_fb = match norm_kind {
        "owner" => "家人",
        "family" => "家人",
        "guest" => "访客",
        "known" => "朋友",
        "stranger" => "陌生人",
        _ => "朋友",
    };
    let name = id.name.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(name_fb);
    let kind_label = match norm_kind {
        "owner" => "本人",
        "family" => "家人",
        "guest" => "访客",
        "known" => "熟人",
        "stranger" => "陌生人",
        _ => "访客",
    };
    template
        .replace("{name}", name)
        .replace("{kind}", kind_label)
        .replace("{hits}", &id.hits.to_string())
}

pub fn resolve_voice_decision(cfg: &VoiceRuleSet, id: &VoiceIdentity) -> VoiceDecision {
    let norm_kind = normalize_kind(id.kind);
    let mut matches: Vec<(i32, &VoiceRule)> = cfg.rules.iter().filter_map(|r| voice_rule_match_score(r, id).map(|s| (s, r))).collect();
    matches.sort_by(|a, b| b.0.cmp(&a.0));
    let best = matches.first().map(|m| m.1);
    let cooldown_seconds = best
        .and_then(|r| r.cooldown_seconds)
        .unwrap_or_else(|| cfg.cooldown_seconds.max(0.0).round() as u64);
    let enabled = if !cfg.enabled {
        false
    } else if norm_kind == "family" {
        // 家人：任一匹配规则显式 enabled:true 且最高优先级组内无 enabled:false 才播
        let has_explicit_enabled = matches.iter().any(|m| m.1.enabled == Some(true));
        let top_disabled = matches
            .first()
            .map(|(top, _)| matches.iter().take_while(|m| m.0 == *top).any(|m| m.1.enabled == Some(false)))
            .unwrap_or(false);
        has_explicit_enabled && !top_disabled
    } else if let Some((top, _)) = matches.first() {
        !matches.iter().take_while(|m| m.0 == *top).any(|m| m.1.enabled == Some(false))
    } else {
        true
    };
    let dedup_key = match best {
        Some(r) if rule_name(r).is_some() => format!("name:{}:{}", norm_kind, rule_name(r).unwrap_or_default()),
        Some(r) if r.cluster_id.is_some() => format!("cluster:{}", r.cluster_id.unwrap_or_default()),
        _ => format!("kind:{norm_kind}"),
    };
    let raw_text = matches
        .iter()
        .map(|m| m.1)
        .filter(|r| r.enabled != Some(false))
        .map(|r| r.text.as_str())
        .find(|t| !t.trim().is_empty())
        .unwrap_or(cfg.text.as_str());
    let mut text = render_text(raw_text, id, &norm_kind).trim().to_string();
    if text.is_empty() {
        text = render_text(&cfg.text, id, &norm_kind).trim().to_string();
    }
    if text.is_empty() {
        text = DEFAULT_VOICE_TEXT.to_string();
    }
    VoiceDecision { enabled, text, dedup_key, cooldown_seconds }
}

// ---------------------------------------------------------------- 原始 YAML 规则操作（保留非目标规则全部字段）

pub fn raw_rules_from_app(app: &AppConfig) -> Vec<Value> {
    app.voice
        .as_ref()
        .and_then(|v| v.get("rules"))
        .and_then(|r| r.as_sequence())
        .cloned()
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq)]
pub struct RuleSelector {
    pub name: Option<String>,
    pub kind: String,
    pub cluster_id: Option<i64>,
}

pub fn build_selector(name: Option<&str>, kind: &str, cluster_id: Option<i64>) -> Result<RuleSelector, String> {
    let kn = normalize_kind(kind);
    if !matches!(kn.as_str(), "owner" | "family" | "guest" | "known" | "stranger" | "ignored" | "blocked") {
        return Err(format!("不支持的身份类别：{kind}"));
    }
    if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(RuleSelector { name: Some(n.to_string()), kind: kn, cluster_id: None });
    }
    let cid = cluster_id.ok_or_else(|| "无名人物语音规则需要提供 cluster_id".to_string())?;
    Ok(RuleSelector { name: None, kind: kn, cluster_id: Some(cid) })
}

pub fn rule_matches_selector(v: &Value, sel: &RuleSelector) -> bool {
    let Some(_m) = v.as_mapping() else { return false };
    let r_cluster = map_get(v, "cluster_id").and_then(|x| x.as_i64());
    let r_name = map_get(v, "name")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let r_kind = map_get(v, "kind").and_then(|x| x.as_str()).map(normalize_kind);
    if let Some(sn) = &sel.name {
        return r_name == Some(sn.as_str())
            && r_cluster.is_none()
            && r_kind.as_deref().map(|k| k == sel.kind).unwrap_or(true);
    }
    sel.cluster_id.is_some() && r_cluster == sel.cluster_id
}

pub fn upsert_or_remove_raw_rule(
    raw: &mut Vec<Value>,
    sel: &RuleSelector,
    text: &str,
    cooldown_seconds: Option<u64>,
    enabled: bool,
    remove: bool,
) {
    if remove {
        raw.retain(|v| !rule_matches_selector(v, sel));
        return;
    }
    let mut m = raw
        .iter()
        .find(|v| rule_matches_selector(v, sel))
        .and_then(|v| v.as_mapping())
        .cloned()
        .unwrap_or_default();
    m.insert(Value::String("name".into()), sel.name.clone().map(Value::String).unwrap_or(Value::Null));
    m.insert(Value::String("kind".into()), Value::String(sel.kind.clone()));
    m.insert(
        Value::String("cluster_id".into()),
        sel.cluster_id.map(|c| Value::Number(Number::from(c))).unwrap_or(Value::Null),
    );
    m.insert(Value::String("text".into()), Value::String(text.to_string()));
    match cooldown_seconds {
        Some(s) => {
            m.insert(Value::String("cooldown_seconds".into()), Value::Number(Number::from(s)));
        }
        None => {
            m.remove(Value::String("cooldown_seconds".into()));
        }
    }
    m.insert(Value::String("enabled".into()), Value::Bool(enabled));

    let mut replaced = false;
    raw.retain_mut(|item| {
        if rule_matches_selector(item, sel) {
            if replaced {
                return false;
            }
            *item = Value::Mapping(m.clone());
            replaced = true;
        }
        true
    });
    if !replaced {
        raw.push(Value::Mapping(m));
    }
}

pub fn migrate_rules_for_rename(raw: &[Value], old_name: &str, new_name: &str) -> (Vec<Value>, usize) {
    let mut count = 0;
    let out = raw
        .iter()
        .map(|v| {
            let mut item = v.clone();
            if let Some(m) = item.as_mapping_mut() {
                if m.get(Value::String("name".into())).and_then(|x| x.as_str()) == Some(old_name) {
                    m.insert(Value::String("name".into()), Value::String(new_name.to_string()));
                    count += 1;
                }
            }
            item
        })
        .collect();
    (out, count)
}

pub fn migrate_rules_for_merge(raw: &[Value], source_name: &str, target_name: &str, target_kind: &str) -> Vec<Value> {
    let mut existing_target_keys: HashSet<String> = HashSet::new();
    for v in raw {
        if map_get(v, "name").and_then(|x| x.as_str()) == Some(target_name) {
            let k = map_get(v, "kind").and_then(|x| x.as_str()).map(normalize_kind).unwrap_or_default();
            existing_target_keys.insert(k);
        }
    }
    let target_key = normalize_kind(target_kind);
    let mut out = Vec::with_capacity(raw.len());
    for v in raw {
        if map_get(v, "name").and_then(|x| x.as_str()) == Some(source_name) {
            let mut item = v.clone();
            if let Some(m) = item.as_mapping_mut() {
                m.insert(Value::String("name".into()), Value::String(target_name.to_string()));
                m.insert(Value::String("kind".into()), Value::String(target_kind.to_string()));
            }
            let key = map_get(&item, "kind").and_then(|x| x.as_str()).map(normalize_kind).unwrap_or_else(|| target_key.clone());
            if existing_target_keys.contains(&key) {
                continue; // 目标已有同 kind 专属规则，丢弃源冗余规则（按目标真实 kind 去重）
            }
            existing_target_keys.insert(key);
            out.push(item);
        } else {
            out.push(v.clone());
        }
    }
    out
}

/// 把引用源已删 cluster_id 的语音规则迁移为目标人物 selector（或目标已有该 selector 时去重删除），不留死规则。
/// 目标已存在的同 selector 规则（无论排在数组哪里）优先保留；多个源 cluster 规则映射到同一目标 selector 时只保留首条。
pub fn migrate_source_cluster_rules_to_target(
    raw: &[Value],
    source_cluster_ids: &[i64],
    target_name: &str,
    target_kind: &str,
) -> Vec<Value> {
    let src_set: HashSet<i64> = source_cluster_ids.iter().copied().collect();
    if src_set.is_empty() {
        return raw.to_vec();
    }
    let sel = RuleSelector { name: Some(target_name.to_string()), kind: normalize_kind(target_kind), cluster_id: None };
    let is_src_cluster_rule = |v: &Value| {
        map_get(v, "cluster_id")
            .and_then(|x| x.as_i64())
            .map(|c| src_set.contains(&c))
            .unwrap_or(false)
    };
    let mut target_exists = raw.iter().any(|v| !is_src_cluster_rule(v) && rule_matches_selector(v, &sel));
    let mut out = Vec::with_capacity(raw.len());
    for v in raw {
        if is_src_cluster_rule(v) {
            if target_exists {
                continue;
            }
            let mut item = v.clone();
            if let Some(m) = item.as_mapping_mut() {
                m.insert(Value::String("name".into()), Value::String(target_name.to_string()));
                m.insert(Value::String("kind".into()), Value::String(sel.kind.clone()));
                m.insert(Value::String("cluster_id".into()), Value::Null);
            }
            target_exists = true;
            out.push(item);
        } else {
            out.push(v.clone());
        }
    }
    out
}

pub fn migrate_cluster_rule_for_name(raw: &[Value], cluster_id: i64, name: &str, kind: &str) -> (Vec<Value>, usize) {
    let target_kind = normalize_kind(kind);
    let mut existing_named: HashSet<String> = HashSet::new();
    for v in raw {
        if map_get(v, "name").and_then(|x| x.as_str()).map(str::trim) == Some(name) {
            let k = map_get(v, "kind").and_then(|x| x.as_str()).map(normalize_kind).unwrap_or_else(|| target_kind.clone());
            existing_named.insert(k);
        }
    }
    let mut migrated = 0;
    let mut out = Vec::with_capacity(raw.len());
    for v in raw {
        let is_cluster_rule = map_get(v, "cluster_id").and_then(|x| x.as_i64()) == Some(cluster_id)
            && map_get(v, "name").and_then(|x| x.as_str()).map(str::trim).unwrap_or("").is_empty();
        if is_cluster_rule {
            if !existing_named.contains(&target_kind) {
                let mut item = v.clone();
                if let Some(m) = item.as_mapping_mut() {
                    m.insert(Value::String("name".into()), Value::String(name.to_string()));
                    m.insert(Value::String("kind".into()), Value::String(target_kind.clone()));
                    m.insert(Value::String("cluster_id".into()), Value::Null);
                }
                existing_named.insert(target_kind.clone());
                out.push(item);
                migrated += 1;
            }
            // 若目标已有同名同 kind 规则，丢弃冗余临时规则（计入已清理数）
            continue;
        }
        out.push(v.clone());
    }
    (out, migrated)
}

fn local_rules_or_fallback(tree: &Value, fallback: &[Value]) -> Vec<Value> {
    tree.get("voice")
        .and_then(|v| v.get("rules"))
        .and_then(|r| r.as_sequence())
        .cloned()
        .unwrap_or_else(|| fallback.to_vec())
}

fn put_local_rules(tree: &mut Value, rules: Value) {
    if !tree.is_mapping() {
        *tree = Value::Mapping(Mapping::new());
    }
    let map = tree.as_mapping_mut().unwrap();
    let voice = map.entry(Value::String("voice".into())).or_insert_with(|| Value::Mapping(Mapping::new()));
    if !voice.is_mapping() {
        *voice = Value::Mapping(Mapping::new());
    }
    voice.as_mapping_mut().unwrap().insert(Value::String("rules".into()), rules);
}

fn restore_local_rules_if(tree: &mut Value, expected_current: &Value, prev: Option<Value>) {
    if !tree.is_mapping() {
        return;
    }
    let cur = tree.get("voice").and_then(|v| v.get("rules")).cloned();
    if cur.as_ref() != Some(expected_current) {
        return;
    }
    if let Some(voice) = tree.get_mut("voice").and_then(|v| v.as_mapping_mut()) {
        match prev {
            Some(p) => { voice.insert(Value::String("rules".into()), p); }
            None => { voice.remove(&Value::String("rules".into())); }
        }
    }
}

/// 在进程级写锁内基于最新 local `voice.rules` 做规则迁移/upsert，保留 `voice.volume` 等并发改动。
/// 写后重载校验失败时仅当 `voice.rules` 仍是本次写入值才条件恢复，绝不用陈旧整文件备份覆盖并发写。
pub fn update_voice_rules_local<T>(
    config_path: &Path,
    root: &Path,
    mutate: impl FnOnce(&[Value]) -> Result<(Vec<Value>, T), String>,
) -> Result<T, String> {
    let fallback = load_config_with_root(config_path, Some(root))
        .map(|a| raw_rules_from_app(&a))
        .unwrap_or_default();
    let (out, prev_rules, written_rules) = update_local_config(config_path, |tree| {
        let prev_rules = tree.get("voice").and_then(|v| v.get("rules")).cloned();
        let current = local_rules_or_fallback(tree, &fallback);
        let (new_rules, out) = mutate(&current)?;
        let written_rules = Value::Sequence(new_rules);
        put_local_rules(tree, written_rules.clone());
        Ok((out, prev_rules, written_rules))
    })?;

    let expected_len = written_rules.as_sequence().map(|s| s.len()).unwrap_or(0);
    let ok = load_config_with_root(config_path, Some(root))
        .ok()
        .and_then(|app| app.voice.as_ref().and_then(|v| v.get("rules")).and_then(|r| r.as_sequence()).map(|s| s.len()))
        .map(|n| n == expected_len)
        .unwrap_or(expected_len == 0 && written_rules.as_sequence().is_some());
    if ok {
        return Ok(out);
    }
    let _ = update_local_config(config_path, |tree| {
        restore_local_rules_if(tree, &written_rules, prev_rules);
        Ok(())
    });
    Err("写入 voice.rules 后重载校验失败，已条件恢复原规则".into())
}

/// 写 `voice.rules` 到主配置旁的 `config.local.yaml`（不动主配置与 voice 其它键）。
pub fn write_voice_rules_to_local(config_path: &Path, root: &Path, raw: &[Value]) -> Result<(), String> {
    update_voice_rules_local(config_path, root, |_| Ok((raw.to_vec(), ())))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonVoiceRuleView {
    pub is_override: bool,
    pub text: String,
    pub cooldown_seconds: Option<u64>,
    pub enabled: bool,
    pub effective_text: String,
    pub default_text: String,
}

pub fn build_voice_rule_view(
    app: &AppConfig,
    name: Option<&str>,
    kind: &str,
    cluster_id: Option<i64>,
) -> Result<PersonVoiceRuleView, String> {
    let sel = build_selector(name, kind, cluster_id)?;
    let raw = raw_rules_from_app(app);
    let explicit_raw = raw.iter().find(|v| rule_matches_selector(v, &sel));
    let explicit = explicit_raw.and_then(|v| parse_rule(v));

    let base = VoiceRuleSet::from_app_config(app);
    let id = VoiceIdentity { kind: &sel.kind, name: sel.name.as_deref(), cluster_id: sel.cluster_id, hits: 1 };
    let effective_text = resolve_voice_decision(&base, &id).text;

    let mut default_set = base.clone();
    default_set.rules = raw
        .iter()
        .filter(|v| !rule_matches_selector(v, &sel))
        .filter_map(parse_rule)
        .collect();
    let default_text = resolve_voice_decision(&default_set, &id).text;

    // family 开关初值与运行时 resolve_voice_decision 同口径（默认 false，显式 enabled:true 才 true），避免只改文案误写 enabled:true 开播
    let view_enabled = if sel.kind == "family" {
        resolve_voice_decision(&base, &id).enabled
    } else {
        explicit.as_ref().and_then(|r| r.enabled).unwrap_or(true)
    };

    Ok(PersonVoiceRuleView {
        is_override: explicit_raw.is_some(),
        text: explicit.as_ref().map(|r| r.text.clone()).unwrap_or_default(),
        cooldown_seconds: explicit.as_ref().and_then(|r| r.cooldown_seconds),
        enabled: view_enabled,
        effective_text,
        default_text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_yaml::Mapping;

    #[test]
    fn concurrent_voice_rule_updates_keep_rules_volume_text_and_no_tmp() {
        let dir = std::env::temp_dir().join(format!("rw-vrules-conc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let main = dir.join("config.yaml");
        std::fs::write(&main, "voice:\n  text: main-default\n").unwrap();
        std::fs::write(
            dir.join("config.local.yaml"),
            "voice:\n  volume: 0.6\n  text: keep-me\n",
        ).unwrap();
        let mut handles = Vec::new();
        for t in 0..8 {
            let m = main.clone();
            let r = dir.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..20 {
                    update_voice_rules_local(&m, &r, |current| {
                        let mut next = current.to_vec();
                        let mut rule = Mapping::new();
                        rule.insert(Value::String("name".into()), Value::String(format!("rule-{t}-{i}")));
                        rule.insert(Value::String("kind".into()), Value::String("known".into()));
                        rule.insert(Value::String("text".into()), Value::String("hi".into()));
                        next.push(Value::Mapping(rule));
                        Ok((next, ()))
                    }).unwrap();
                }
            }));
        }
        let mv = main.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..20 {
                rw_core::config::set_local_value(&mv, "voice.volume", &format!("0.{}", 50 + (i % 40))).unwrap();
            }
        }));
        for h in handles { h.join().unwrap(); }
        let doc: Value = serde_yaml::from_str(
            &std::fs::read_to_string(dir.join("config.local.yaml")).unwrap(),
        ).unwrap();
        assert_eq!(doc["voice"]["rules"].as_sequence().unwrap().len(), 160);
        assert_eq!(doc["voice"]["text"].as_str(), Some("keep-me"));
        assert!(doc["voice"]["volume"].as_f64().is_some());
        let names: std::collections::HashSet<_> = doc["voice"]["rules"].as_sequence().unwrap().iter()
            .filter_map(|r| r.get("name").and_then(|x| x.as_str())).collect();
        assert_eq!(names.len(), 160, "所有并发追加的唯一规则都在");
        let tmp: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(tmp.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn vr_cfg(yaml: &str) -> VoiceRuleSet {
        let v: Value = serde_yaml::from_str(yaml).unwrap();
        VoiceRuleSet::from_voice_value(Some(&v))
    }

    #[test]
    fn t4_voice_rules_family_guest_selector_and_ignored_blocked_views() {
        assert_eq!(normalize_kind("family_enter"), "family");
        assert_eq!(normalize_kind("guest_enter"), "guest");

        let sel_f = build_selector(Some("妈妈"), "family", None).unwrap();
        assert_eq!((sel_f.name.as_deref(), sel_f.kind.as_str(), sel_f.cluster_id), (Some("妈妈"), "family", None));
        let sel_g = build_selector(None, "guest", Some(7)).unwrap();
        assert_eq!((sel_g.name.as_deref(), sel_g.kind.as_str(), sel_g.cluster_id), (None, "guest", Some(7)));
        let sel_s = build_selector(None, "stranger", Some(7)).unwrap();
        assert_eq!(sel_s.kind, "stranger");
        assert!(build_selector(Some("已忽"), "ignored", None).is_ok());
        assert!(build_selector(None, "ignored", Some(8)).is_ok());
        assert!(build_selector(Some("已拉"), "blocked", None).is_ok());
        assert!(build_selector(None, "blocked", Some(9)).is_ok());
        assert!(build_selector(Some("x"), "alien", None).is_err());

        let app = AppConfig::default();
        for (name, kind, cid) in [
            (Some("已忽略甲".to_string()), "ignored", None),
            (None, "ignored", Some(11)),
            (Some("已拉黑甲".to_string()), "blocked", None),
            (None, "blocked", Some(12)),
        ] {
            assert!(build_voice_rule_view(&app, name.as_deref(), kind, cid).is_ok(), "view kind={kind} name={name:?}");
        }
        assert!(build_voice_rule_view(&app, Some("妈妈"), "family", None).is_ok());
        assert!(build_voice_rule_view(&app, Some("小陈"), "guest", None).is_ok());
    }

    #[test]
    fn t4_dual_impl_consistency_table() {
        let cases: Vec<(&str, Option<&str>, Option<i64>, &str, bool, &str)> = vec![
            ("owner_enter", None, None, "enabled: true\ntext: '默认 {name} {kind}'\nrules: []\n", true, "默认 家人 本人"),
            ("owner_enter", Some("爸爸"), None, "enabled: true\ntext: 默认\nrules:\n  - {name: 爸爸, kind: owner, text: '欢迎{name}', enabled: true}\n", true, "欢迎爸爸"),
            ("family_enter", None, None, "enabled: true\ntext: '默认 {name} {kind}'\nrules: []\n", false, "默认 家人 家人"),
            ("family_enter", Some("妈妈"), None, "enabled: true\ntext: 默认\nrules:\n  - {kind: family, text: '类别 {name} {kind}'}\n", false, "类别 妈妈 家人"),
            ("family_enter", None, None, "enabled: true\ntext: 默认\nrules:\n  - {kind: family, text: '类别 {name}', enabled: true}\n", true, "类别 家人"),
            ("family_enter", Some("妈妈"), None, "enabled: true\ntext: 默认\nrules:\n  - {kind: family, text: '类别', enabled: true}\n  - {name: 妈妈, kind: family, text: '专属', enabled: false}\n", false, "类别"),
            ("family_enter", Some("妈妈"), None, "enabled: true\ntext: 默认\nrules:\n  - {name: 妈妈, kind: family, text: 'A', enabled: true}\n  - {name: 妈妈, kind: family, text: 'B', enabled: false}\n", false, "A"),
            ("family_enter", None, Some(9), "enabled: true\ntext: 默认\nrules:\n  - {cluster_id: 9, kind: family, text: '簇家人 {kind}', enabled: true}\n", true, "簇家人 家人"),
            ("guest_enter", None, None, "enabled: true\ntext: '{name}（{kind}）'\nrules: []\n", true, "访客（访客）"),
            ("guest", Some("小陈"), None, "enabled: true\ntext: '默认 {name} {kind}'\nrules:\n  - {kind: guest, text: '来客 {name} {kind}', enabled: false}\n", false, "默认 小陈 访客"),
            ("known_enter", None, None, "enabled: true\ntext: '{name}（{kind}）'\nrules: []\n", true, "朋友（熟人）"),
            ("stranger_enter", None, None, "enabled: true\ntext: '{name}（{kind}）'\nrules: []\n", true, "陌生人（陌生人）"),
            ("family_enter", None, None, "enabled: false\ntext: '默认 {name}'\nrules:\n  - {kind: family, text: '家人', enabled: true}\n", false, "家人"),
        ];
        for (kind, name, cid, yaml, exp_en, exp_text) in cases {
            let set = vr_cfg(yaml);
            let d = resolve_voice_decision(&set, &VoiceIdentity { kind, name, cluster_id: cid, hits: 2 });
            assert_eq!(d.enabled, exp_en, "kind={kind} name={name:?} yaml={yaml}");
            assert_eq!(d.text, exp_text, "kind={kind} name={name:?} yaml={yaml}");
        }
        let parsed = vr_cfg(r#"rules:
  - {kind: family, text: 家}
  - {kind: guest, text: 客}
  - {kind: blocked, text: 拉}
  - {kind: ignored, text: 忽}
  - {kind: alien, text: 外}
"#);
        assert_eq!(parsed.rules.len(), 2, "只放行 family/guest，拒绝 blocked/ignored/alien");
    }

    #[test]
    fn t4_fix1_family_enabled_all_matches_true_and_top_disabled() {
        let yaml1 = r#"enabled: true
text: 默认
rules:
  - kind: family
    text: 类别文案
    enabled: true
  - name: 妈妈
    text: 妈妈文案
"#;
        let id = VoiceIdentity { kind: "family_enter", name: Some("妈妈"), cluster_id: None, hits: 1 };
        let cfg1 = vr_cfg(yaml1);
        let d1 = resolve_voice_decision(&cfg1, &id);
        assert!(d1.enabled, "低优先级 enabled:true 且高分组无 false 时 family 应播");
        assert_eq!(d1.text, "妈妈文案");

        let yaml2 = r#"enabled: true
text: 默认
rules:
  - kind: family
    text: 类别文案
    enabled: true
  - name: 妈妈
    text: 妈妈静音
    enabled: false
  - name: 妈妈
    text: 妈妈文案
"#;
        let cfg2 = vr_cfg(yaml2);
        let d2 = resolve_voice_decision(&cfg2, &id);
        assert!(!d2.enabled, "最高优先级组含 enabled:false 时 family 不播");
        assert_eq!(d2.text, "妈妈文案", "禁用规则文本不参与选择，回退到未禁用的妈妈文案");

        let mut cfg3_off = vr_cfg(yaml1);
        cfg3_off.enabled = false;
        assert!(!resolve_voice_decision(&cfg3_off, &id).enabled);
    }

    #[test]
    fn t4_fix1_family_view_enabled_matches_runtime_decision() {
        fn app_with_voice(yaml: &str) -> AppConfig {
            let mut app = AppConfig::default();
            app.voice = Some(serde_yaml::from_str(yaml).unwrap());
            app
        }
        // 1) 有名 family selector：无规则 / enabled:None / enabled:true
        let app_none = app_with_voice("enabled: true\ntext: 默认\nrules: []\n");
        let v1 = build_voice_rule_view(&app_none, Some("妈妈"), "family", None).unwrap();
        assert!(!v1.enabled, "family 有名无规则 view.enabled 应为 false");

        let app_unset = app_with_voice("enabled: true\ntext: 默认\nrules:\n  - {name: 妈妈, kind: family, text: '妈妈专属'}\n");
        let v2 = build_voice_rule_view(&app_unset, Some("妈妈"), "family", None).unwrap();
        assert!(!v2.enabled, "family 规则 enabled:None 时 view.enabled 应为 false");

        let app_true = app_with_voice("enabled: true\ntext: 默认\nrules:\n  - {name: 妈妈, kind: family, text: '妈妈专属', enabled: true}\n");
        let v3 = build_voice_rule_view(&app_true, Some("妈妈"), "family", None).unwrap();
        assert!(v3.enabled, "family 规则 enabled:true 时 view.enabled 应为 true");

        // 规则禁用导致运行时不播 → view.enabled 也为 false
        let app_disabled = app_with_voice("enabled: true\ntext: 默认\nrules:\n  - {kind: family, text: '类别', enabled: true}\n  - {name: 妈妈, kind: family, text: '专属', enabled: false}\n");
        let v3b = build_voice_rule_view(&app_disabled, Some("妈妈"), "family", None).unwrap();
        assert!(!v3b.enabled, "family 被禁用规则压顶时 view.enabled 应为 false");

        // 2) 无名 family selector（cluster_id）：无规则 / enabled:None / enabled:true
        let u1 = build_voice_rule_view(&app_none, None, "family", Some(77)).unwrap();
        assert!(!u1.enabled, "family 无名无规则 view.enabled 应为 false");

        let app_u_unset = app_with_voice("enabled: true\ntext: 默认\nrules:\n  - {cluster_id: 77, kind: family, text: '簇家人'}\n");
        let u2 = build_voice_rule_view(&app_u_unset, None, "family", Some(77)).unwrap();
        assert!(!u2.enabled, "family 无名规则 enabled:None 时 view.enabled 应为 false");

        let app_u_true = app_with_voice("enabled: true\ntext: 默认\nrules:\n  - {cluster_id: 77, kind: family, text: '簇家人', enabled: true}\n");
        let u3 = build_voice_rule_view(&app_u_true, None, "family", Some(77)).unwrap();
        assert!(u3.enabled, "family 无名规则 enabled:true 时 view.enabled 应为 true");

        // 非 family kind 保持原 view.enabled 行为（无规则或未填 enabled 默认 true）
        let g = build_voice_rule_view(&app_none, Some("小陈"), "guest", None).unwrap();
        assert!(g.enabled, "非 family kind view.enabled 默认 true 不变");
        let g2 = build_voice_rule_view(&app_with_voice("enabled: true\ntext: 默认\nrules:\n  - {name: 小陈, kind: guest, text: '客'}\n"), Some("小陈"), "guest", None).unwrap();
        assert!(g2.enabled, "非 family kind 规则未填 enabled 时 view.enabled 仍默认 true");
    }
}
