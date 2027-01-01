//! 双阈值三态判定 + 模板库 + 多帧 Top-K 聚合
pub const EMBED_DIM: usize = 512;

#[derive(Clone, Debug, PartialEq)]
pub struct Embedding(pub [f32; EMBED_DIM]);

impl Embedding {
    pub fn norm(&self) -> f32 {
        self.0.iter().map(|v| v * v).sum::<f32>().sqrt()
    }
    pub fn normalize_in_place(&mut self) {
        let n = self.norm();
        if n > 1e-12 && n.is_finite() {
            for v in self.0.iter_mut() {
                *v /= n;
            }
        }
    }
    pub fn l2_normalized(&self) -> Embedding {
        let mut e = self.clone();
        e.normalize_in_place();
        e
    }
    pub fn cosine(&self, other: &Embedding) -> f32 {
        let (mut dot, mut na, mut nb) = (0f32, 0f32, 0f32);
        for i in 0..EMBED_DIM {
            dot += self.0[i] * other.0[i];
            na += self.0[i] * self.0[i];
            nb += other.0[i] * other.0[i];
        }
        let d = (na * nb).sqrt();
        if d < 1e-12 || !d.is_finite() {
            0.0
        } else {
            dot / d
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Match,
    Uncertain,
    Stranger,
}

/// sim >= hi -> Match；sim >= lo -> Uncertain；否则 Stranger
pub fn decide(sim: f32, hi: f32, lo: f32) -> Decision {
    if sim >= hi {
        Decision::Match
    } else if sim >= lo {
        Decision::Uncertain
    } else {
        Decision::Stranger
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersonKind {
    Owner,
    Known,
    Family,
    Guest,
    Stranger,
    Blocked,
    Ignored,
}

impl PersonKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            PersonKind::Owner => "owner",
            PersonKind::Known => "known",
            PersonKind::Family => "family",
            PersonKind::Guest => "guest",
            PersonKind::Stranger => "stranger",
            PersonKind::Blocked => "blocked",
            PersonKind::Ignored => "ignored",
        }
    }
    pub fn from_str(s: &str) -> Option<PersonKind> {
        match s {
            "owner" => Some(PersonKind::Owner),
            "known" => Some(PersonKind::Known),
            "family" => Some(PersonKind::Family),
            "guest" => Some(PersonKind::Guest),
            "stranger" => Some(PersonKind::Stranger),
            "blocked" => Some(PersonKind::Blocked),
            "ignored" => Some(PersonKind::Ignored),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Template {
    pub name: String,
    pub kind: PersonKind,
    pub variant: String,
    pub emb: Embedding,
}

#[derive(Clone, Debug, Default)]
pub struct TemplateStore {
    pub templates: Vec<Template>,
}

impl TemplateStore {
    pub fn new() -> Self {
        Self { templates: Vec::new() }
    }
    /// 返回该身份第一个非空模板名（供语音规则匹配回退称呼使用）。
    pub fn first_name_for_kind(&self, kind: PersonKind) -> Option<String> {
        self.templates
            .iter()
            .find(|t| t.kind == kind && !t.name.trim().is_empty())
            .map(|t| t.name.clone())
    }
    pub fn add(&mut self, name: &str, kind: PersonKind, emb: Embedding, variant: &str) {
        self.templates.push(Template {
            name: name.to_string(),
            kind,
            variant: variant.to_string(),
            emb: emb.l2_normalized(),
        });
    }
    pub fn best_match(&self, emb: &Embedding) -> Option<(String, PersonKind, f32)> {
        let mut best: Option<(&Template, f32)> = None;
        for t in &self.templates {
            let s = emb.cosine(&t.emb);
            if best.as_ref().map(|(_, bs)| s > *bs).unwrap_or(true) {
                best = Some((t, s));
            }
        }
        best.map(|(t, s)| (t.name.clone(), t.kind, s))
    }
    /// 返回 (决策, 命中模板)；sim < lo 时模板为 None（进入陌生人聚类）
    pub fn decide(&self, emb: &Embedding, hi: f32, lo: f32) -> (Decision, Option<(String, PersonKind, f32)>) {
        match self.best_match(emb) {
            Some((n, k, s)) if s >= lo => (decide(s, hi, lo), Some((n, k, s))),
            _ => (Decision::Stranger, None),
        }
    }
}

use std::collections::HashMap;

/// 多帧聚合的模板隔离键：`(kind.as_str(), 模板 name)`。
pub type TemplateKey = (String, String);

/// 多帧 uncertain 收集：按模板 key 分桶隔离，在 window 内取 Top-K 相似度均值。
///
/// 旧的无 key `observe`/`resolve` 保留用于非模板调用与原有聚合单测（统一写入内部默认桶）；
/// 身份裁决（`Pipeline`）只使用按模板 `(kind, name)` 隔离的 `observe_for`/`resolve_for`。
#[derive(Clone, Debug)]
pub struct MultiFrameAggregator {
    window_ms: u64,
    top_k: usize,
    samples: HashMap<TemplateKey, Vec<(u64, f32)>>,
}

impl MultiFrameAggregator {
    const DEFAULT_BUCKET: &'static str = "__default__";
    /// 单个 key 在窗口内最多保留的样本条数（`top_k` 的倍数），保证内存有界。
    const PER_KEY_CAP_FACTOR: usize = 64;

    pub fn new(window_ms: u64, top_k: usize) -> Self {
        Self { window_ms, top_k: top_k.max(1), samples: HashMap::new() }
    }

    fn legacy_key() -> TemplateKey {
        (Self::DEFAULT_BUCKET.to_string(), Self::DEFAULT_BUCKET.to_string())
    }

    /// 旧 API（兼容保留）：写入默认共享桶，不区分模板；模板身份聚合请用 `observe_for`。
    pub fn observe(&mut self, ts_ms: u64, sim: f32) {
        self.observe_for(Self::legacy_key(), ts_ms, sim);
    }

    /// 旧 API（兼容保留）：读取默认共享桶 Top-K 均值；模板身份聚合请用 `resolve_for`。
    pub fn resolve(&self, now_ms: u64) -> Option<f32> {
        self.resolve_for(&Self::legacy_key(), now_ms)
    }

    /// 为指定模板 key 记录一次相似度，并清理所有 key 的窗口外旧样本与空队列 key。
    pub fn observe_for(&mut self, key: TemplateKey, ts_ms: u64, sim: f32) {
        for vals in self.samples.values_mut() {
            vals.retain(|(ts, _)| ts_ms.saturating_sub(*ts) <= self.window_ms);
        }
        self.samples.retain(|_, vals| !vals.is_empty());
        let cap = Self::PER_KEY_CAP_FACTOR * self.top_k;
        let entry = self.samples.entry(key).or_default();
        entry.push((ts_ms, sim));
        if entry.len() > cap {
            entry.sort_by_key(|(ts, _)| *ts);
            entry.drain(..entry.len() - cap);
        }
    }

    /// 读取指定模板 key 在 `now_ms` 时刻窗口内的 Top-K 相似度均值。
    /// 忽略未来时间戳样本（`ts > now_ms`，防止时钟回拨混入未来分）与窗口外过期样本。
    pub fn resolve_for(&self, key: &TemplateKey, now_ms: u64) -> Option<f32> {
        let mut vals: Vec<f32> = self
            .samples
            .get(key)?
            .iter()
            .filter(|(ts, _)| *ts <= now_ms && now_ms.saturating_sub(*ts) <= self.window_ms)
            .map(|(_, s)| *s)
            .collect();
        if vals.is_empty() {
            return None;
        }
        vals.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        vals.truncate(self.top_k);
        Some(vals.iter().sum::<f32>() / vals.len() as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tkey(kind: &str, name: &str) -> TemplateKey {
        (kind.to_string(), name.to_string())
    }

    #[test]
    fn keyed_multiframe_isolates_interleaved_templates() {
        let mut agg = MultiFrameAggregator::new(2500, 3);
        let ka = tkey("owner", "Alec");
        let kb = tkey("known", "张三");
        agg.observe_for(ka.clone(), 1000, 0.8);
        agg.observe_for(kb.clone(), 1010, 0.1);
        agg.observe_for(ka.clone(), 1020, 0.8);
        agg.observe_for(kb.clone(), 1030, 0.1);
        agg.observe_for(ka.clone(), 1040, 0.8);
        agg.observe_for(kb.clone(), 1050, 0.1);

        let ma = agg.resolve_for(&ka, 1100).expect("A 应有窗口内聚合分");
        let mb = agg.resolve_for(&kb, 1100).expect("B 应有窗口内聚合分");
        assert!((ma - 0.8).abs() < 1e-5, "A 聚合分不应受 B 影响: {ma}");
        assert!((mb - 0.1).abs() < 1e-5, "B 聚合分不应受 A 高分抬升: {mb}");
        assert!(agg.resolve_for(&tkey("known", "未出现"), 1100).is_none());
    }

    #[test]
    fn keyed_multiframe_ignores_future_samples_and_keeps_topk_semantics() {
        let mut agg = MultiFrameAggregator::new(2500, 3);
        let ka = tkey("owner", "Alec");
        agg.observe_for(ka.clone(), 1000, 0.40);
        agg.observe_for(ka.clone(), 1100, 0.35);
        // 时钟回拨：库中已有 ts=1200 的样本，now 回退到 1150 时 ts=1200 属未来样本不得参与均值
        agg.observe_for(ka.clone(), 1200, 0.99);
        let m = agg.resolve_for(&ka, 1150).expect("有非未来样本");
        assert!((m - 0.375).abs() < 1e-5, "未来样本不得计入均值: {m}");
        assert!(agg.resolve_for(&ka, 900).is_none(), "now 早于所有样本时不应有均值");

        // top-K 语义：超过 top_k=3 个有效样本只取最高 3 个均值（0.99 在 now=1300 已不再属未来）
        agg.observe_for(ka.clone(), 1210, 0.50);
        agg.observe_for(ka.clone(), 1220, 0.30);
        let m3 = agg.resolve_for(&ka, 1300).unwrap();
        let exp = (0.99f32 + 0.50 + 0.40) / 3.0;
        assert!((m3 - exp).abs() < 1e-5, "应保持 top-K 均值语义: {m3} vs {exp}");
    }

    #[test]
    fn keyed_multiframe_expires_old_samples_and_cleans_empty_keys() {
        let mut agg = MultiFrameAggregator::new(1000, 3);
        let ka = tkey("owner", "Alec");
        let kb = tkey("known", "张三");
        agg.observe_for(ka.clone(), 0, 0.9);
        agg.observe_for(kb.clone(), 500, 0.5);

        // now=1100 时 A(0) 已过期（超出 1000ms 窗口），B(500) 仍在窗口内
        assert!(agg.resolve_for(&ka, 1100).is_none(), "过期样本不得计入窗口");
        assert!((agg.resolve_for(&kb, 1100).unwrap() - 0.5).abs() < 1e-5);

        // 新观测触发过期清理：空队列对应 key 一并移除
        agg.observe_for(kb.clone(), 2000, 0.4);
        assert!(!agg.samples.contains_key(&ka), "空队列 key 应从 map 清理");
        assert_eq!(agg.samples.len(), 1, "仅保留仍有窗口内样本的 key");

        // 高频写入下每 key 内存有界
        for i in 0..500u64 {
            agg.observe_for(kb.clone(), 2100 + i, 0.3);
        }
        assert!(agg.samples[&kb].len() <= 64 * 3, "单 key 样本数应有上限");
    }

    #[test]
    fn t4_person_kind_family_guest_roundtrip_and_first_name() {
        for k in [PersonKind::Owner, PersonKind::Family, PersonKind::Guest, PersonKind::Known, PersonKind::Stranger, PersonKind::Blocked, PersonKind::Ignored] {
            assert_eq!(PersonKind::from_str(k.as_str()), Some(k));
        }
        assert_eq!(PersonKind::Family.as_str(), "family");
        assert_eq!(PersonKind::Guest.as_str(), "guest");
        assert_eq!(PersonKind::from_str("family"), Some(PersonKind::Family));
        assert_eq!(PersonKind::from_str("guest"), Some(PersonKind::Guest));
        assert_eq!(PersonKind::from_str("known"), Some(PersonKind::Known));
        assert_eq!(PersonKind::from_str("alien"), None);

        let mut store = TemplateStore::new();
        assert_eq!(store.first_name_for_kind(PersonKind::Owner), None);
        store.add("  ", PersonKind::Owner, Embedding([1.0; EMBED_DIM]), "blank");
        store.add("爸爸", PersonKind::Owner, Embedding([0.0, 1.0].into_iter().chain(vec![0.0; EMBED_DIM - 2]).collect::<Vec<_>>().try_into().unwrap()), "base");
        store.add("妈妈", PersonKind::Family, Embedding([1.0; EMBED_DIM]), "base");
        assert_eq!(store.first_name_for_kind(PersonKind::Owner).as_deref(), Some("爸爸"), "跳过空名取第一个非空模板名");
        assert_eq!(store.first_name_for_kind(PersonKind::Family).as_deref(), Some("妈妈"));
        assert_eq!(store.first_name_for_kind(PersonKind::Guest), None);
    }
}
