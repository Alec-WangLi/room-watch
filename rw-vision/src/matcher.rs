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
    Stranger,
    Blocked,
    Ignored,
}

impl PersonKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            PersonKind::Owner => "owner",
            PersonKind::Known => "known",
            PersonKind::Stranger => "stranger",
            PersonKind::Blocked => "blocked",
            PersonKind::Ignored => "ignored",
        }
    }
    pub fn from_str(s: &str) -> Option<PersonKind> {
        match s {
            "owner" => Some(PersonKind::Owner),
            "known" => Some(PersonKind::Known),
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

/// 多帧 uncertain 收集：window 内取 Top-K 相似度均值
#[derive(Clone, Debug)]
pub struct MultiFrameAggregator {
    window_ms: u64,
    top_k: usize,
    samples: Vec<(u64, f32)>,
}

impl MultiFrameAggregator {
    pub fn new(window_ms: u64, top_k: usize) -> Self {
        Self { window_ms, top_k: top_k.max(1), samples: Vec::new() }
    }
    pub fn observe(&mut self, ts_ms: u64, sim: f32) {
        self.samples.push((ts_ms, sim));
    }
    pub fn resolve(&self, now_ms: u64) -> Option<f32> {
        let mut vals: Vec<f32> = self
            .samples
            .iter()
            .filter(|(ts, _)| now_ms.saturating_sub(*ts) <= self.window_ms)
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
