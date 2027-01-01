//! 可单测的核心流水线：触发帧 + 人形框 → 抓拍 → 录像触发 → 人脸识别/陌生人聚类
//! → 通知草稿（rw-core policy）→ 事件入库 + outbox 入队（dry-run 只写事件）。
//!
//! 识别结果通过 `FrameRecognizer` 注入：生产用 `VisionRecognizer`（rw-vision），单测用假输出。
use std::fs;
use std::path::{Path, PathBuf};

use rw_core::config::{effective_channels, effective_event_channels, AppConfig, NotifyConfig};
use rw_core::outbox::{enqueue_conn, Outbox};
use rw_core::paths::{resolve_captures_dir, resolve_from, resolve_outbox_db, DataPaths};
use rw_core::policy::{compose_enter, resolve_kind, EnterSignal, PolicyOutput};
use rw_core::store::{insert_event_conn, EventStore};
use rw_media::record::Recorder;
use rw_media::snapshot::{snapshot_path_millis, video_path_for, write_jpeg, LocalStamp};
use rw_media::{Detection, Frame};
use rw_vision::{
    decide, ClusterConfig, ClusterUpdate, Decision, Embedding, MultiFrameAggregator, ObserveMeta,
    PersonKind, StrangerIndex, TemplateStore, VisionConfig, EMBED_DIM,
};
use ort::environment::Environment;
use serde::Deserialize;
use serde_json::json;

/// 一次人脸分析的注入输出（不依赖真实人脸图）。
#[derive(Debug, Clone)]
pub struct FaceObservation {
    pub embedding: Embedding,
    pub alt_embedding: Option<Embedding>,
    pub quality: f32,
    pub face_path: Option<String>,
}

/// 识别后端注入口：返回 `Ok(None)` = 无有效脸 / 质量门控拒绝。
pub trait FrameRecognizer: Send {
    fn analyze(&mut self, frame: &Frame, detection: Option<&Detection>) -> Result<Option<FaceObservation>, String>;
}

/// 录像器注入口：生产用 `rw_media::Recorder`，单测用只计调用次数的假录制器。
pub trait TriggerRecorder {
    /// 当前是否在录像。
    fn recording(&self) -> bool;
    /// 开始录像（失败不得留下可用路径）。
    fn start(&mut self, path: &Path, now_ms: u64) -> Result<PathBuf, String>;
}

impl TriggerRecorder for Recorder {
    fn recording(&self) -> bool {
        Recorder::recording(self)
    }
    fn start(&mut self, path: &Path, now_ms: u64) -> Result<PathBuf, String> {
        Recorder::start(self, path, now_ms)
    }
}

// ---------------------------------------------------------------- 真实识别实现（rw-vision）

pub struct VisionRecognizer {
    vision: rw_vision::OnnxVision,
    cfg: VisionConfig,
    padding: i64,
}

impl VisionRecognizer {
    /// 复用调用方已初始化的 ORT 环境（与 YOLO 检测器共用一个 Environment）。
    pub fn load_with_env(env: Environment, cfg: VisionConfig, models_dir: &Path, padding: i64) -> Result<Self, String> {
        let vision = rw_vision::OnnxVision::load_with_env(env, &cfg, models_dir, None)?;
        Ok(Self { vision, cfg, padding: padding.max(0) })
    }

    pub fn load(cfg: VisionConfig, models_dir: &Path, padding: i64) -> Result<Self, String> {
        let vision = rw_vision::OnnxVision::load(&cfg, models_dir, None)?;
        Ok(Self { vision, cfg, padding: padding.max(0) })
    }
}

/// 人形框外扩 padding 并夹到画面内；无框时用全帧。
fn crop_roi(frame: &Frame, det: Option<&Detection>, padding: i64) -> Result<image::RgbImage, String> {
    let (w, h) = (frame.width as i64, frame.height as i64);
    if w <= 0 || h <= 0 || frame.rgb.len() != (w * h * 3) as usize {
        return Err(format!("帧数据非法: {}x{} rgb={}", frame.width, frame.height, frame.rgb.len()));
    }
    let (x0, y0, x1, y1) = match det {
        Some(d) => {
            let ax0 = ((d.x1 as f64).floor() as i64 - padding).clamp(0, w - 1);
            let ay0 = ((d.y1 as f64).floor() as i64 - padding).clamp(0, h - 1);
            let ax1 = ((d.x2 as f64).ceil() as i64 + padding).clamp(ax0 + 1, w);
            let ay1 = ((d.y2 as f64).ceil() as i64 + padding).clamp(ay0 + 1, h);
            (ax0, ay0, ax1, ay1)
        }
        None => (0, 0, w, h),
    };
    let (rw, rh) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let mut buf = Vec::with_capacity(rw * rh * 3);
    for y in y0..y1 {
        let start = ((y * w + x0) * 3) as usize;
        let end = start + rw * 3;
        buf.extend_from_slice(&frame.rgb[start..end]);
    }
    image::RgbImage::from_raw(rw as u32, rh as u32, buf).ok_or_else(|| "ROI 构造失败".to_string())
}

impl FrameRecognizer for VisionRecognizer {
    fn analyze(&mut self, frame: &Frame, detection: Option<&Detection>) -> Result<Option<FaceObservation>, String> {
        let roi = crop_roi(frame, detection, self.padding)?;
        let out = self.vision.analyze_roi(&roi, &self.cfg)?;
        Ok(out.analysis.map(|a| FaceObservation {
            embedding: a.embedding,
            alt_embedding: a.alt_embedding,
            quality: a.hit.det_score,
            face_path: None,
        }))
    }
}

// ---------------------------------------------------------------- 模板库加载（data/identity/templates.json）

#[derive(Deserialize)]
struct TemplateJson {
    name: String,
    kind: String,
    variant: String,
    emb: Vec<f32>,
}

#[derive(Deserialize)]
struct TemplateFile {
    templates: Vec<TemplateJson>,
}

/// 读取 `rw-vision-cli enroll` 产出的模板 JSON；文件不存在 = 空库（全部按陌生人处理）。
pub fn load_template_store(path: &Path) -> Result<TemplateStore, String> {
    let mut store = TemplateStore::new();
    if !path.exists() {
        return Ok(store);
    }
    let s = fs::read_to_string(path).map_err(|e| format!("读取模板库失败 {}: {e}", path.display()))?;
    let f: TemplateFile = serde_json::from_str(&s).map_err(|e| format!("解析模板库失败 {}: {e}", path.display()))?;
    for t in f.templates {
        let mut v = [0f32; EMBED_DIM];
        let n = t.emb.len().min(EMBED_DIM);
        v[..n].copy_from_slice(&t.emb[..n]);
        let kind = PersonKind::from_str(&t.kind).ok_or_else(|| format!("模板库 kind 非法: {}", t.kind))?;
        store.add(&t.name, kind, Embedding(v), &t.variant);
    }
    Ok(store)
}

// ---------------------------------------------------------------- Pipeline

pub struct PipelineParts {
    pub captures_root: PathBuf,
    pub dry_run: bool,
    pub snapshot_quality: u8,
    pub record_enabled: bool,
    /// 无有效脸时策略：`alert`（当陌生人报）/ `ignore`（当已忽略人物静默）
    pub unknown_policy: String,
    pub outbox: Outbox,
    pub notify: NotifyConfig,
    pub template_store: TemplateStore,
    /// 模板库文件路径（用于热重载）；None = 不做热重载（单测直接注入 store 时）
    pub template_store_path: Option<PathBuf>,
    pub stranger_index: StrangerIndex,
    pub vision_cfg: VisionConfig,
    pub recognizer: Box<dyn FrameRecognizer>,
    /// 时间注入（单测用）；None = rw_core::now_ms()
    pub now_ms_override: Option<i64>,
    pub stamp_override: Option<LocalStamp>,
}

pub struct Pipeline {
    captures_root: PathBuf,
    dry_run: bool,
    snapshot_quality: u8,
    record_enabled: bool,
    unknown_policy: String,
    outbox: Outbox,
    notify: NotifyConfig,
    store: TemplateStore,
    /// 模板库文件路径与上次加载时的指纹（长度 + mtime）；变化即热重载
    templates_path: Option<PathBuf>,
    templates_fp: Option<(u64, u128)>,
    stranger: StrangerIndex,
    vision_cfg: VisionConfig,
    aggregator: MultiFrameAggregator,
    recognizer: Box<dyn FrameRecognizer>,
    now_ms_override: Option<i64>,
    stamp_override: Option<LocalStamp>,
}

pub struct TriggerInput {
    pub ts_ms: i64,
    pub frame: Frame,
    pub detections: Vec<Detection>,
    pub stamp: LocalStamp,
}

#[derive(Debug, Clone)]
pub struct PipelineOutcome {
    pub jpg_path: PathBuf,
    pub video_path: Option<PathBuf>,
    pub event_id: i64,
    pub kind: String,
    pub name: Option<String>,
    pub cluster_id: Option<i64>,
    pub label: String,
    pub text: String,
    pub hits: u32,
    pub prompt: bool,
    pub prompt_event_id: Option<i64>,
    pub enqueued: Vec<i64>,
    pub dry_run: bool,
    /// 本次触发是否真的启动了录像（Owner/Ignored/record.enabled=false 时为 false）
    pub video_started: bool,
    pub video_error: Option<String>,
    /// 识别失败时的降级信息（已按 unknown_policy 处理）
    pub recognition_error: Option<String>,
    /// 模板库热重载失败信息（此时沿用旧模板库，不阻断触发）
    pub template_error: Option<String>,
    /// 本帧是否识别到人脸观测（供语音 require_face 判定）
    pub face_detected: bool,
}

fn format_stamp_from_stem(stem: &str) -> String {
    let b = stem.as_bytes();
    // 兼容 HHMMSS 与 HHMMSS_mmm_NNNN（后段忽略，仅显示 HH:MM:SS）
    if b.len() >= 6 && b[..6].iter().all(|c| c.is_ascii_digit()) && (b.len() == 6 || b[6] == b'_') {
        format!("{}:{}:{}", &stem[0..2], &stem[2..4], &stem[4..6])
    } else if stem.is_empty() {
        "录像".to_string()
    } else {
        stem.to_string()
    }
}

fn val_str<'a>(v: Option<&'a serde_yaml::Value>, key: &str) -> Option<&'a str> {
    v.and_then(|x| x.get(key)).and_then(|x| x.as_str())
}

fn val_f64(v: Option<&serde_yaml::Value>, key: &str, default: f64) -> f64 {
    v.and_then(|x| x.get(key))
        .and_then(|x| x.as_f64().or_else(|| x.as_u64().map(|n| n as f64)).or_else(|| x.as_i64().map(|n| n as f64)))
        .unwrap_or(default)
}

fn val_bool(v: Option<&serde_yaml::Value>, key: &str, default: bool) -> bool {
    v.and_then(|x| x.get(key)).and_then(|x| x.as_bool()).unwrap_or(default)
}

/// 模板库路径：`identity.store`（若配置）否则 `<root>/data/identity/templates.json`。
pub fn template_store_path(root: &Path, cfg: &AppConfig) -> PathBuf {
    match val_str(cfg.identity.as_ref(), "store").or_else(|| val_str(cfg.identity.as_ref(), "templates")) {
        Some(p) if !p.trim().is_empty() => resolve_from(root, p.trim()),
        _ => DataPaths::new(root).identity_dir().join("templates.json"),
    }
}

/// 模板库文件指纹：(字节数, mtime 纳秒)。文件不存在 → None。
fn template_fingerprint(path: &Path) -> Option<(u64, u128)> {
    let m = fs::metadata(path).ok()?;
    let mt = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((m.len(), mt))
}

pub fn cluster_config(vision: &VisionConfig) -> ClusterConfig {
    ClusterConfig {
        cluster_threshold: vision.thresholds.cluster,
        prompt_after_hits: vision.stranger.prompt_after_hits,
        hit_dedup_ms: (vision.stranger.hit_dedup_seconds as i64) * 1000,
    }
}

impl Pipeline {
    /// 生产入口：从数据根 + AppConfig 打开 outbox / vision.db / 模板库。
    pub fn open(root: &Path, cfg: &AppConfig, dry_run: bool, recognizer: Box<dyn FrameRecognizer>) -> Result<Self, String> {
        let paths = DataPaths::new(root);
        let db_path = resolve_outbox_db(root, cfg);
        let outbox = Outbox::open(&db_path, &cfg.outbox)?;
        let store_path = template_store_path(root, cfg);
        let store = load_template_store(&store_path)?;
        let templates_fp = template_fingerprint(&store_path);
        let stranger = StrangerIndex::open(&paths.vision_db(), cluster_config(&cfg.vision))?;
        let captures_root = resolve_captures_dir(root, cfg);
        let snapshot_quality = val_f64(cfg.snapshot.as_ref(), "jpeg_quality", 90.0).clamp(1.0, 100.0) as u8;
        let record_enabled = val_bool(cfg.record.as_ref(), "enabled", true);
        let unknown_policy = val_str(cfg.identity.as_ref(), "unknown_policy").unwrap_or("alert").trim().to_ascii_lowercase();
        let aggregator = MultiFrameAggregator::new(cfg.vision.multi_frame.window_ms, cfg.vision.multi_frame.top_k);
        Ok(Self {
            captures_root,
            dry_run,
            snapshot_quality,
            record_enabled,
            unknown_policy,
            outbox,
            notify: cfg.notify.clone(),
            store,
            templates_path: Some(store_path),
            templates_fp,
            stranger,
            vision_cfg: cfg.vision.clone(),
            aggregator,
            recognizer,
            now_ms_override: None,
            stamp_override: None,
        })
    }

    /// 单测/嵌入入口：全部依赖直接注入。
    pub fn with_parts(parts: PipelineParts) -> Self {
        let aggregator = MultiFrameAggregator::new(
            parts.vision_cfg.multi_frame.window_ms,
            parts.vision_cfg.multi_frame.top_k,
        );
        let templates_fp = parts.template_store_path.as_deref().and_then(template_fingerprint);
        Self {
            captures_root: parts.captures_root,
            dry_run: parts.dry_run,
            snapshot_quality: parts.snapshot_quality,
            record_enabled: parts.record_enabled,
            unknown_policy: parts.unknown_policy,
            outbox: parts.outbox,
            notify: parts.notify,
            store: parts.template_store,
            templates_path: parts.template_store_path,
            templates_fp,
            stranger: parts.stranger_index,
            vision_cfg: parts.vision_cfg,
            aggregator,
            recognizer: parts.recognizer,
            now_ms_override: parts.now_ms_override,
            stamp_override: parts.stamp_override,
        }
    }

    pub fn outbox(&self) -> &Outbox {
        &self.outbox
    }

    /// 更新当前生效的通知配置（供 watcher 热重载后同步入队扇出）。
    pub fn set_notify(&mut self, cfg: NotifyConfig) {
        self.notify = cfg;
    }

    /// 录像收尾成功后补发独立视频通知（仅支持视频且开启 send_video 的企业微信渠道）。
    /// 首条事件通知只带文字+抓拍图，避免上传/播放未写完 moov 的 mp4。
    pub fn enqueue_video_notice(&self, video_path: &Path, ts_ms: i64) -> Result<Option<i64>, String> {
        if self.dry_run {
            return Ok(None);
        }
        if !video_path.is_file() {
            return Ok(None);
        }
        let channels = effective_channels(&self.notify);
        if !channels.iter().any(|c| c == "wecom_bot") || !self.notify.wecom_bot.send_video || !self.notify.wecom_bot.events {
            return Ok(None);
        }
        let bytes = fs::metadata(video_path).map(|m| m.len()).unwrap_or(0);
        let mb = bytes as f64 / (1024.0 * 1024.0);
        let stem = video_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let stamp = format_stamp_from_stem(stem);
        let payload = json!({
            "text": format!("{stamp} 房间录像（{mb:.1} MB）"),
            "severity": "event",
            "ts_ms": ts_ms,
            "kind": "video",
            "label": "",
            "name": null,
            "hits": 0,
            "snapshot_path": null,
            "video_path": video_path.to_string_lossy(),
        })
        .to_string();
        let dedup = format!("video:{}", video_path.to_string_lossy());
        self.outbox.enqueue("wecom_bot", Some(&dedup), &payload, rw_core::now_ms())
    }

    fn now_ms(&self, fallback: i64) -> i64 {
        self.now_ms_override.unwrap_or(fallback)
    }

    /// 模板库热重载：`templates.json` 指纹变化时重新加载（人工标记/录入后无需重启即生效）。
    /// 返回 `Some(err)` = 重载失败（文件损坏/读失败），此时保留旧模板库，不阻断本次触发。
    fn reload_templates_if_changed(&mut self) -> Option<String> {
        let path = self.templates_path.clone()?;
        let fp = template_fingerprint(&path);
        if fp == self.templates_fp {
            return None;
        }
        let Some(fp) = fp else {
            // 文件暂时不存在：保留当前模板库，等文件出现后下次再加载
            self.templates_fp = None;
            return None;
        };
        match load_template_store(&path) {
            Ok(store) => {
                self.store = store;
                self.templates_fp = Some(fp);
                None
            }
            // 失败时不动指纹 → 下次触发继续重试
            Err(e) => Some(e),
        }
    }

    fn pick_primary(dets: &[Detection]) -> Option<&Detection> {
        dets.iter().max_by(|a, b| {
            let aa = (a.x2 - a.x1).max(0.0) * (a.y2 - a.y1).max(0.0);
            let ba = (b.x2 - b.x1).max(0.0) * (b.y2 - b.y1).max(0.0);
            aa.partial_cmp(&ba).unwrap_or(std::cmp::Ordering::Equal)
        })
    }

    fn best_over(&self, obs: &FaceObservation) -> (Option<(String, PersonKind, f32)>, Option<Embedding>) {
        let mut best: Option<((String, PersonKind, f32), Embedding)> =
            self.store.best_match(&obs.embedding).map(|m| (m, obs.embedding.clone()));
        if let Some(alt) = &obs.alt_embedding {
            if let Some(m) = self.store.best_match(alt) {
                if best.as_ref().map(|(b, _)| m.2 > b.2).unwrap_or(true) {
                    best = Some((m, alt.clone()));
                }
            }
        }
        match best {
            Some((m, e)) => (Some(m), Some(e)),
            None => (None, None),
        }
    }

    /// 识别结果 → (kind, name, cluster, 使用的 embedding)。
    fn resolve_identity(
        &mut self,
        sample: Option<FaceObservation>,
        ts_ms: i64,
        jpg_path: &str,
    ) -> Result<(PersonKind, Option<String>, Option<ClusterUpdate>, Option<Embedding>), String> {
        let Some(obs) = sample else {
            return Ok(match self.unknown_policy.as_str() {
                "ignore" => (PersonKind::Ignored, None, None, None),
                _ => (PersonKind::Stranger, None, None, None),
            });
        };
        let (best, emb_owned) = self.best_over(&obs);
        let ts_u = ts_ms.max(0) as u64;
        let hi = self.vision_cfg.thresholds.high;
        let lo = self.vision_cfg.thresholds.low;
        if let Some((name, tkind, sim)) = &best {
            // 多帧聚合只按当前命中的模板 key 分桶记录与读取；best=None 时不灌入任何模板 key
            let key = (tkind.as_str().to_string(), name.clone());
            self.aggregator.observe_for(key.clone(), ts_u, *sim);
            let agg = self.aggregator.resolve_for(&key, ts_u).unwrap_or(*sim);
            if agg >= lo {
                let decision = decide(agg, hi, lo);
                let kind = resolve_kind(decision, Some(*tkind));
                // 只有高置信 Decision::Match 才直接采用模板身份；Uncertain 落入陌生人聚类
                if decision == Decision::Match && kind != PersonKind::Stranger {
                    let out_name = match kind {
                        PersonKind::Family | PersonKind::Guest | PersonKind::Known | PersonKind::Blocked | PersonKind::Ignored => {
                            Some(name.clone())
                        }
                        PersonKind::Owner | PersonKind::Stranger => None,
                    };
                    return Ok((kind, out_name, None, emb_owned));
                }
            }
        }
        // 陌生人：用较高相似度的 embedding 入聚类
        let emb = emb_owned.unwrap_or_else(|| obs.embedding.clone());
        let update = self.stranger.observe(
            &emb,
            ObserveMeta { quality: obs.quality, source: "agent".into(), face_path: Some(jpg_path.to_string()) },
            ts_ms,
        )?;
        let kind = self
            .stranger
            .person_kind(update.person_id)
            .and_then(|k| PersonKind::from_str(&k))
            .unwrap_or(PersonKind::Stranger);
        Ok((kind, None, Some(update), Some(emb)))
    }

    /// 语音规则匹配用的姓名：优先 outcome.name，其次 owner 模板名，再其次聚类所属 DB person.name。
    pub fn voice_identity_name(&self, o: &PipelineOutcome) -> Option<String> {
        if let Some(n) = o.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(n.to_string());
        }
        if o.kind == "owner_enter" {
            if let Some(n) = self.store.first_name_for_kind(PersonKind::Owner) {
                return Some(n);
            }
        }
        if let Some(cid) = o.cluster_id {
            if let Some(n) = self.stranger.person_name_by_cluster(cid) {
                return Some(n);
            }
        }
        None
    }

    fn prompt_already_recorded(&self, cluster_id: Option<i64>) -> Result<bool, String> {
        self.outbox.db().with_conn(|c| {
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE kind='stranger_mark_prompt' AND cluster_id IS ?1",
                    rusqlite_params(cluster_id),
                    |r| r.get(0),
                )
                .map_err(|e| e.to_string())?;
            Ok(n > 0)
        })
    }

    /// 把一条策略输出落库（事件 + outbox 扇出；prompt 事件按 cluster 幂等只落一次）。
    pub fn persist_output(
        &mut self,
        out: &PolicyOutput,
        ts_ms: i64,
        snapshot_path: Option<&str>,
        // 仅用于首条通知 payload；录像路径已由 compose_enter 写进事件行，首条通知固定置空（收尾后再单独推送）。
        _video_path: Option<&str>,
    ) -> Result<(i64, Option<i64>, Vec<i64>), String> {
        let payload = json!({
            "text": out.text,
            "severity": out.severity,
            "ts_ms": ts_ms,
            "kind": out.event.kind,
            "label": out.event.label,
            "name": out.event.name,
            "hits": out.event.hits,
            "snapshot_path": snapshot_path,
            // 首条通知不带录像：此时 ffmpeg 尚未收尾（无 moov），上传/播放都会失败。
            // 事件行仍保留 video_path，收尾后由 enqueue_video_notice 单独推送视频。
            "video_path": null,
        })
        .to_string();
        let mut ev = out.event.clone();
        let now = self.now_ms(ts_ms);
        let channels = effective_event_channels(&self.notify);
        let mut enqueued: Vec<i64> = Vec::new();
        let event_id: i64;

        if self.dry_run || out.suppressed || channels.is_empty() {
            let store = EventStore::new(self.outbox.db().clone());
            event_id = store.insert_event(&mut ev)?;
        } else if channels.len() == 1 {
            // 单渠道：rw-core 提供的「事件 + 入队」同事务接口
            let (eid, oid) = self.outbox.insert_event_and_enqueue(
                &mut ev,
                &channels[0],
                Some(&out.dedup_key),
                &payload,
                now,
            )?;
            event_id = eid;
            if let Some(id) = oid {
                enqueued.push(id);
            }
        } else {
            // 多渠道：同一事务里只写一条事件，再逐渠道扇出入队
            let settings = self.outbox.settings().clone();
            let dedup = out.dedup_key.clone();
            let (eid, oids) = self.outbox.db().with_tx(|tx| {
                let eid = insert_event_conn(tx, &mut ev)?;
                let mut ids = Vec::new();
                for ch in &channels {
                    // outbox.dedup_key 全局唯一：多渠道时按渠道加后缀，避免渠道之间互相吞
                    let ch_key = format!("{dedup}@channel:{ch}");
                    if let Some(oid) = enqueue_conn(tx, ch, Some(&ch_key), &payload, now, &settings)? {
                        ids.push(oid);
                    }
                }
                Ok((eid, ids))
            })?;
            event_id = eid;
            enqueued = oids;
        }

        // prompt 事件：同簇只落一次（dry-run 与真实入队同一规则）
        let mut prompt_event_id = None;
        if let Some(pe) = &out.prompt_event {
            if !self.prompt_already_recorded(pe.cluster_id)? {
                let mut pe2 = pe.clone();
                let store = EventStore::new(self.outbox.db().clone());
                prompt_event_id = Some(store.insert_event(&mut pe2)?);
            }
        }
        Ok((event_id, prompt_event_id, enqueued))
    }

    /// 触发处理主入口。
    ///
    /// 顺序固定为：抓拍 jpg → 提特征/身份判定 → 录像决策 → 策略（compose_enter）→ 落库/入队。
    /// 录像矩阵（`record.enabled` 为真时）：Guest / Known / Stranger / Blocked 录像；
    /// Owner（推照片文字不录像）/ Family（本地留存不推送不录像）/ Ignored（静默不录像）不录像。
    pub fn handle_trigger(
        &mut self,
        input: TriggerInput,
        recorder: Option<&mut dyn TriggerRecorder>,
    ) -> Result<PipelineOutcome, String> {
        let stamp = self.stamp_override.clone().unwrap_or_else(|| input.stamp.clone());
        let jpg = snapshot_path_millis(&self.captures_root, &stamp, input.ts_ms);
        write_jpeg(&jpg, &input.frame, self.snapshot_quality)?;
        let jpg_str = jpg.to_string_lossy().to_string();

        // —— 先识别身份（原顺序是先启动录像，导致本人也被录）——
        // 身份判定前热重载模板库：人工标记/录入后无需重启即生效
        let template_error = self.reload_templates_if_changed();
        let primary = Self::pick_primary(&input.detections).cloned();
        let rec_res = self.recognizer.analyze(&input.frame, primary.as_ref());
        let (sample, recognition_error) = match rec_res {
            Ok(s) => (s, None),
            Err(e) => (None, Some(e)),
        };
        let face_detected = sample.is_some();
        let (kind, name, cluster, _emb) = self.resolve_identity(sample, input.ts_ms, &jpg_str)?;
        let hits = cluster.as_ref().map(|c| c.hits).unwrap_or(1).max(1);

        // —— 录像决策：仅会通知的非本人身份 + record.enabled 才启动 ——
        let mut video_started = false;
        let mut video_error = None;
        let mut video_opt: Option<PathBuf> = None;
        if should_start_recording(self.record_enabled, kind) {
            if let Some(rec) = recorder {
                if !rec.recording() {
                    let video_buf = video_path_for(&jpg);
                    match rec.start(&video_buf, input.ts_ms.max(0) as u64) {
                        Ok(_) => {
                            video_started = true;
                            video_opt = Some(video_buf);
                        }
                        Err(e) => video_error = Some(e),
                    }
                }
                // 上一段录像仍在进行中：本次不重复启动，也不给事件挂一个不存在的 mp4 路径。
            }
        }
        let video_str = video_opt.as_ref().map(|p| p.to_string_lossy().to_string());

        let sig = EnterSignal {
            ts_ms: input.ts_ms,
            kind,
            name: name.as_deref(),
            cluster: cluster.as_ref(),
            hits,
            person_id: cluster.as_ref().map(|c| c.person_id),
            snapshot_path: Some(&jpg_str),
            video_path: video_str.as_deref(),
        };
        let out = compose_enter(&sig);
        let (event_id, prompt_event_id, enqueued) =
            self.persist_output(&out, input.ts_ms, Some(&jpg_str), video_str.as_deref())?;

        Ok(PipelineOutcome {
            jpg_path: jpg,
            video_path: video_opt,
            event_id,
            kind: out.event.kind.clone(),
            name: name.clone(),
            cluster_id: cluster.as_ref().map(|c| c.cluster_id),
            label: out.event.label.clone(),
            text: out.text.clone(),
            hits,
            prompt: out.event.prompt,
            prompt_event_id,
            enqueued,
            dry_run: self.dry_run,
            video_started,
            video_error,
            template_error,
            recognition_error,
            face_detected,
        })
    }
}

fn rusqlite_params(cluster_id: Option<i64>) -> [Option<i64>; 1] {
    [cluster_id]
}

/// 录像矩阵：`record.enabled` 且身份属于 Guest/Known/Stranger/Blocked 才录像。
/// Owner（推照片文字）/ Family（本地留存不推送）/ Ignored（静默）都不录像。
fn should_start_recording(record_enabled: bool, kind: PersonKind) -> bool {
    record_enabled
        && matches!(
            kind,
            PersonKind::Known | PersonKind::Guest | PersonKind::Stranger | PersonKind::Blocked
        )
}

// ---------------------------------------------------------------- 单测

#[cfg(test)]
pub mod test_support {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use rw_core::config::OutboxConfig;
    use rw_media::Frame;
    
    pub fn temp_root(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::var("RW_TEST_TMP").unwrap_or_else(|_| "D:/Rust/tmp/p2c_check".to_string());
        let n = N.fetch_add(1, Ordering::SeqCst);
        let d = PathBuf::from(base).join(format!("unit_{}_{}_{}", tag, std::process::id(), n));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    pub fn basis(i: usize) -> Embedding {
        let mut v = [0f32; EMBED_DIM];
        v[i % EMBED_DIM] = 1.0;
        Embedding(v)
    }

    pub fn tiny_frame() -> Frame {
        Frame { rgb: vec![16u8; 8 * 8 * 3], width: 8, height: 8, ts_ms: 0 }
    }

    /// 脚本化假识别器：按队列依次返回结果（队列空 = 无脸）。
    pub struct FakeRecognizer {
        pub script: VecDeque<Result<Option<FaceObservation>, String>>,
    }

    impl FakeRecognizer {
        pub fn new(items: Vec<Result<Option<FaceObservation>, String>>) -> Self {
            Self { script: items.into() }
        }
    }

    impl FrameRecognizer for FakeRecognizer {
        fn analyze(&mut self, _frame: &Frame, _det: Option<&Detection>) -> Result<Option<FaceObservation>, String> {
            self.script.pop_front().unwrap_or(Ok(None))
        }
    }

    pub fn face(emb: Embedding) -> Result<Option<FaceObservation>, String> {
        Ok(Some(FaceObservation { embedding: emb, alt_embedding: None, quality: 0.9, face_path: None }))
    }

    /// 假录制器：只记录 `start` 调用（不启 ffmpeg），可注入启动失败。
    pub struct FakeRecorder {
        pub starts: Vec<PathBuf>,
        pub recording: bool,
        pub fail_with: Option<String>,
    }

    impl FakeRecorder {
        pub fn new() -> Self {
            Self { starts: Vec::new(), recording: false, fail_with: None }
        }
        pub fn already_recording() -> Self {
            Self { starts: Vec::new(), recording: true, fail_with: None }
        }
    }

    impl TriggerRecorder for FakeRecorder {
        fn recording(&self) -> bool {
            self.recording
        }
        fn start(&mut self, path: &Path, _now_ms: u64) -> Result<PathBuf, String> {
            if let Some(e) = &self.fail_with {
                return Err(e.clone());
            }
            self.starts.push(path.to_path_buf());
            self.recording = true;
            Ok(path.to_path_buf())
        }
    }

    pub fn parts(root: &Path, dry_run: bool, unknown_policy: &str, rec: FakeRecognizer) -> PipelineParts {
        let outbox_cfg = OutboxConfig::default();
        let outbox = Outbox::open_in_memory(&outbox_cfg).unwrap();
        let mut notify = NotifyConfig::default();
        notify.channel = "wecom_bot".into();
        let vision_cfg = VisionConfig::default();
        let stranger = StrangerIndex::open_in_memory(cluster_config(&vision_cfg)).unwrap();
        PipelineParts {
            captures_root: root.join("data/captures"),
            dry_run,
            snapshot_quality: 85,
            record_enabled: true,
            unknown_policy: unknown_policy.into(),
            outbox,
            notify,
            template_store: TemplateStore::new(),
            template_store_path: None,
            stranger_index: stranger,
            vision_cfg,
            recognizer: Box::new(rec),
            now_ms_override: None,
            stamp_override: Some(LocalStamp::from_parts(2026, 12, 26, 8, 0, 0)),
        }
    }

    pub fn input(ts_ms: i64) -> TriggerInput {
        TriggerInput {
            ts_ms,
            frame: tiny_frame(),
            detections: Vec::new(),
            stamp: LocalStamp::from_parts(2026, 12, 26, 8, 0, 0),
        }
    }

    pub fn count_pending(p: &Pipeline) -> usize {
        p.outbox().len_pending().unwrap()
    }

    pub fn count_events(p: &Pipeline, kind: &str) -> i64 {
        p.outbox()
            .db()
            .with_conn(|c| {
                c.query_row("SELECT COUNT(*) FROM events WHERE kind=?1", [kind], |r| r.get(0))
                    .map_err(|e| e.to_string())
            })
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn owner_and_known_store() -> (TemplateStore, Embedding, Embedding) {
        let mut store = TemplateStore::new();
        let e_owner = basis(0);
        let e_known = basis(1);
        store.add("owner", PersonKind::Owner, e_owner.clone(), "base");
        store.add("张三", PersonKind::Known, e_known.clone(), "base");
        (store, e_owner, e_known)
    }

    #[test]
    fn pipeline_open_uses_configured_outbox_db_and_snapshot_dir() {
        let root = temp_root("pipe_open_cfg_paths");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yaml"),
            r#"snapshot:
  dir: custom_shots
outbox:
  database: var/db/custom.db
"#,
        )
        .unwrap();
        let mut cfg = rw_core::load_config_with_root(&root.join("config.yaml"), Some(&root)).unwrap();
        // 显式模拟未归一的相对路径 cfg（防止退回到相对 CWD 的 PathBuf::from 隐患）
        cfg.outbox.database = "var/db/custom.db".into();
        let mut p = Pipeline::open(&root, &cfg, false, Box::new(FakeRecognizer::new(vec![]))).unwrap();
        assert_eq!(p.captures_root, root.join("custom_shots"));
        let out = p.handle_trigger(input(1_700_000_000_123), None).unwrap();
        assert!(out.jpg_path.starts_with(root.join("custom_shots")), "抓拍必须写入 custom_shots: {:?}", out.jpg_path);
        assert!(out.jpg_path.exists());
        assert!(root.join("var/db/custom.db").is_file(), "事件库必须是 root 下 custom.db");
        assert!(!root.join("var/db/outbox.db").exists(), "不得写默认 outbox.db");
        let rows: i64 = p.outbox().db().with_conn(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap())
        }).unwrap();
        assert_eq!(rows, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn format_stamp_from_stem_accepts_millis_suffix() {
        assert_eq!(format_stamp_from_stem("120530"), "12:05:30");
        assert_eq!(format_stamp_from_stem("120530_123"), "12:05:30");
        assert_eq!(format_stamp_from_stem("120530_123_0001"), "12:05:30");
        assert_eq!(format_stamp_from_stem(""), "录像");
        assert_eq!(format_stamp_from_stem("12a530"), "12a530");
        assert_eq!(format_stamp_from_stem("12a530_123"), "12a530_123");
        assert_eq!(format_stamp_from_stem("120530x123"), "120530x123");
        assert_eq!(format_stamp_from_stem("12345"), "12345");
    }

    #[test]
    fn handle_trigger_millis_names_never_collide() {
        let root = temp_root("millis_unique_names");
        let p_parts = parts(&root, false, "alert", FakeRecognizer::new(vec![]));
        let mut p = Pipeline::with_parts(p_parts);
        let out1 = p.handle_trigger(input(1_700_000_000_123), None).unwrap();
        let out2 = p.handle_trigger(input(1_700_000_000_123), None).unwrap();
        assert_ne!(out1.jpg_path, out2.jpg_path, "同一秒/同一毫秒两次触发必须生成不同抓拍路径，不互相覆盖");
        let s1 = out1.jpg_path.file_stem().unwrap().to_str().unwrap().to_string();
        let s2 = out2.jpg_path.file_stem().unwrap().to_str().unwrap().to_string();
        assert!(s1.starts_with("080000_"), "stem 应以 HHMMSS_ 开头: {s1}");
        assert!(s2.starts_with("080000_"), "stem 应以 HHMMSS_ 开头: {s2}");
        assert!(out1.jpg_path.exists() && out2.jpg_path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn owner_does_not_produce_video_path() {
        let root = temp_root("owner_novideo");
        let (store, e_owner, _) = owner_and_known_store();
        let mut p_parts = parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_owner)]));
        p_parts.template_store = store;
        let mut p = Pipeline::with_parts(p_parts);
        let out = p.handle_trigger(input(1_000_000), None).unwrap();
        assert!(out.jpg_path.exists(), "抓拍 jpg 应落盘");
        assert!(out.video_path.is_none(), "本人触发不应产生录像路径: {:?}", out.video_path);
        assert!(!out.video_started, "本人触发不应启动录像");
        assert_eq!(out.kind, "owner_enter");
        assert_eq!(count_pending(&p), 1);
    }

    #[test]
    fn owner_trigger_sends_photo_only_without_recording() {
        let root = temp_root("owner");
        let (store, e_owner, _) = owner_and_known_store();
        let mut p_parts = parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_owner)]));
        p_parts.template_store = store;
        let mut p = Pipeline::with_parts(p_parts);
        let mut rec = FakeRecorder::new();
        let out = p.handle_trigger(input(1_000_000), Some(&mut rec)).unwrap();
        assert!(out.jpg_path.exists(), "抓拍 jpg 应落盘");
        assert_eq!(out.kind, "owner_enter");
        assert_eq!(out.label, "owner");
        assert_eq!(out.text, "本人进入房间");
        assert_eq!(out.name, None, "Owner 不破坏原 resolve_identity 契约，靠 kind:owner 规则");
        assert_eq!(out.cluster_id, None);
        assert!(!out.prompt);
        // 本人：不调用 recorder.start、无录像路径、无录像错误
        assert!(rec.starts.is_empty(), "本人不该启动录像: {:?}", rec.starts);
        assert!(!rec.recording(), "本人触发后不应处于录像中");
        assert!(!out.video_started);
        assert!(out.video_path.is_none(), "{:?}", out.video_path);
        assert!(out.video_error.is_none());
        // 通知照常：照片+文字
        assert_eq!(out.enqueued.len(), 1);
        assert_eq!(count_pending(&p), 1);
        let items = p.outbox().list_all(10).unwrap();
        assert_eq!(items.len(), 1);
        let payload = items[0].payload();
        assert!(payload["video_path"].is_null(), "首条通知不应携带录像: {payload}");
        assert_eq!(
            payload["snapshot_path"].as_str(),
            Some(out.jpg_path.to_string_lossy().as_ref())
        );
        assert_eq!(payload["text"].as_str(), Some("本人进入房间"));
        // 事件行也不留悬空录像路径
        let store_db = rw_core::EventStore::new(p.outbox().db().clone());
        let ev = store_db.get(out.event_id).unwrap().unwrap();
        assert_eq!(ev.snapshot_path.as_deref(), Some(out.jpg_path.to_string_lossy().as_ref()));
        assert_eq!(ev.video_path, None, "本人事件不应带录像路径");
        assert_eq!(ev.kind, "owner_enter");
        // 不产生「录像生成中」sidecar
        assert!(!rw_media::record::recording_marker_for(&video_path_for(&out.jpg_path)).exists());
    }

    #[test]
    fn video_notice_only_when_wecom_video_enabled_and_dedup_by_path() {
        let root = temp_root("vnotice");
        let dir = root.join("data/captures/2026-12-26");
        fs::create_dir_all(&dir).unwrap();
        let mp4 = dir.join("080000.mp4");
        fs::write(&mp4, b"0123456789").unwrap();

        // 默认 wecom_bot + send_video=true：入队一条仅视频通知（不重复抓拍图）
        let p = Pipeline::with_parts(parts(&root, false, "alert", FakeRecognizer::new(vec![])));
        let id = p.enqueue_video_notice(&mp4, 3_000_000).unwrap().expect("应入队视频通知");
        let item = p.outbox().get(id).unwrap().unwrap();
        assert_eq!(item.channel, "wecom_bot");
        let payload = item.payload();
        assert_eq!(payload["video_path"].as_str(), Some(mp4.to_string_lossy().as_ref()));
        assert!(payload["snapshot_path"].is_null());
        let text = payload["text"].as_str().unwrap_or("");
        assert!(text.contains("房间录像") && text.contains("08:00:00"), "text={text}");
        assert!(!text.contains("已压缩"), "未发生转码压缩不得宣称已压缩: {text}");
        assert_eq!(p.enqueue_video_notice(&mp4, 3_000_000).unwrap(), None, "同路径 dedup");

        // send_video=false：不入队
        let mut parts_off = parts(&root, false, "alert", FakeRecognizer::new(vec![]));
        parts_off.notify.wecom_bot.send_video = false;
        let p_off = Pipeline::with_parts(parts_off);
        assert_eq!(p_off.enqueue_video_notice(&mp4, 3_000_000).unwrap(), None);

        // 非 wecom_bot 渠道：不入队
        let mut parts_ch = parts(&root, false, "alert", FakeRecognizer::new(vec![]));
        parts_ch.notify.channels = Some(vec!["webhook".into()]);
        let p_ch = Pipeline::with_parts(parts_ch);
        assert_eq!(p_ch.enqueue_video_notice(&mp4, 3_000_000).unwrap(), None);

        // dry-run / 文件不存在：不入队
        let p_dry = Pipeline::with_parts(parts(&root, true, "alert", FakeRecognizer::new(vec![])));
        assert_eq!(p_dry.enqueue_video_notice(&mp4, 3_000_000).unwrap(), None);
        assert_eq!(p.enqueue_video_notice(&dir.join("missing.mp4"), 3_000_000).unwrap(), None);
    }

    #[test]
    fn stranger_trigger_records_and_first_notice_has_null_video() {
        let root = temp_root("stranger_rec");
        let e_s = basis(5);
        let mut p = Pipeline::with_parts(parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_s)])));
        let mut rec = FakeRecorder::new();
        let out = p.handle_trigger(input(7_000_000), Some(&mut rec)).unwrap();
        assert_eq!(out.kind, "stranger_enter");
        // 启动录像一次，路径与抓拍同名
        assert_eq!(rec.starts.len(), 1, "陌生人应启动一次录像");
        assert!(rec.recording());
        assert!(out.video_started);
        let vp = out.video_path.clone().expect("陌生人触发应有录像路径");
        assert_eq!(vp, video_path_for(&out.jpg_path));
        assert_eq!(vp.extension().unwrap(), "mp4");
        assert_eq!(vp.file_stem(), out.jpg_path.file_stem());
        // 首条通知立即入队且不带录像（此时 ffmpeg 未收尾）
        assert_eq!(out.enqueued.len(), 1);
        assert_eq!(count_pending(&p), 1);
        let first = p.outbox().get(out.enqueued[0]).unwrap().unwrap();
        let payload = first.payload();
        assert!(payload["video_path"].is_null(), "首条通知不得携带录像: {payload}");
        assert_eq!(
            payload["snapshot_path"].as_str(),
            Some(out.jpg_path.to_string_lossy().as_ref())
        );
        // 事件行保留录像路径（收尾后按路径单独推视频）
        let ev = rw_core::EventStore::new(p.outbox().db().clone()).get(out.event_id).unwrap().unwrap();
        assert_eq!(ev.video_path.as_deref(), Some(vp.to_string_lossy().as_ref()));

        // 模拟收尾完成（ffmpeg 正常退出写出现文件）→ 追加独立视频通知
        fs::write(&vp, b"finalized-mp4-bytes").unwrap();
        let vid = p.enqueue_video_notice(&vp, 7_020_000).unwrap().expect("收尾后应入队视频通知");
        let item = p.outbox().get(vid).unwrap().unwrap();
        assert_eq!(item.channel, "wecom_bot");
        let vpayload = item.payload();
        assert_eq!(vpayload["video_path"].as_str(), Some(vp.to_string_lossy().as_ref()));
        assert!(vpayload["snapshot_path"].is_null());
        assert_eq!(vpayload["kind"].as_str(), Some("video"));
        assert_eq!(count_pending(&p), 2, "首条照片+文字 + 收尾后视频通知");
        // 同路径不重复入队
        assert_eq!(p.enqueue_video_notice(&vp, 7_020_000).unwrap(), None);
    }

    #[test]
    fn known_trigger_starts_recording() {
        let root = temp_root("known_rec");
        let (store, _, e_known) = owner_and_known_store();
        let mut p_parts = parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_known)]));
        p_parts.template_store = store;
        let mut p = Pipeline::with_parts(p_parts);
        let mut rec = FakeRecorder::new();
        let out = p.handle_trigger(input(8_000_000), Some(&mut rec)).unwrap();
        assert_eq!(out.kind, "known_enter");
        assert_eq!(out.label, "known");
        assert_eq!(rec.starts.len(), 1, "家人/访客应启动录像");
        assert!(rec.recording());
        assert!(out.video_started);
        let vp = out.video_path.clone().expect("Known 触发应有录像路径");
        assert_eq!(vp, video_path_for(&out.jpg_path));
        let ev = rw_core::EventStore::new(p.outbox().db().clone()).get(out.event_id).unwrap().unwrap();
        assert_eq!(ev.video_path.as_deref(), Some(vp.to_string_lossy().as_ref()));
        assert_eq!(count_pending(&p), 1);
        let payload = p.outbox().get(out.enqueued[0]).unwrap().unwrap().payload();
        assert!(payload["video_path"].is_null());
        assert!(payload["snapshot_path"].as_str().is_some());
    }

    #[test]
    fn blocked_trigger_starts_recording() {
        let root = temp_root("blocked_rec");
        let mut store = TemplateStore::new();
        let e = basis(2);
        store.add("可疑", PersonKind::Blocked, e.clone(), "base");
        let mut p_parts = parts(&root, false, "alert", FakeRecognizer::new(vec![face(e)]));
        p_parts.template_store = store;
        let mut p = Pipeline::with_parts(p_parts);
        let mut rec = FakeRecorder::new();
        let out = p.handle_trigger(input(8_100_000), Some(&mut rec)).unwrap();
        assert_eq!(out.kind, "blocked_enter");
        assert_eq!(rec.starts.len(), 1, "拉黑人员也应录像");
        assert!(out.video_started);
        assert!(out.video_path.is_some());
        assert_eq!(count_pending(&p), 1);
    }

    #[test]
    fn ignored_and_unknown_ignore_never_record_or_push() {
        let root = temp_root("ignored_rec");
        // unknown_policy=ignore 且无脸 → Ignored
        let mut p = Pipeline::with_parts(parts(&root, false, "ignore", FakeRecognizer::new(vec![Ok(None)])));
        let mut rec = FakeRecorder::new();
        let out = p.handle_trigger(input(9_000_000), Some(&mut rec)).unwrap();
        assert_eq!(out.kind, "ignored_enter");
        assert_eq!(out.label, "ignored");
        assert!(rec.starts.is_empty(), "Ignored 不应启动录像: {:?}", rec.starts);
        assert!(!rec.recording());
        assert!(!out.video_started);
        assert!(out.video_path.is_none());
        assert!(out.enqueued.is_empty());
        assert_eq!(count_pending(&p), 0, "Ignored 不推送");
        let ev = rw_core::EventStore::new(p.outbox().db().clone()).get(out.event_id).unwrap().unwrap();
        assert_eq!(ev.video_path, None);
        assert!(!rw_media::record::recording_marker_for(&video_path_for(&out.jpg_path)).exists());

        // 已登记为 Ignored 的模板人物同样不录不推
        let root2 = temp_root("ignored_tpl");
        let mut store = TemplateStore::new();
        let e = basis(3);
        store.add("邻居", PersonKind::Ignored, e.clone(), "base");
        let mut p_parts = parts(&root2, false, "alert", FakeRecognizer::new(vec![face(e)]));
        p_parts.template_store = store;
        let mut p2 = Pipeline::with_parts(p_parts);
        let mut rec2 = FakeRecorder::new();
        let out2 = p2.handle_trigger(input(9_100_000), Some(&mut rec2)).unwrap();
        assert_eq!(out2.kind, "ignored_enter");
        assert!(rec2.starts.is_empty(), "Ignored 模板人物不应启动录像");
        assert_eq!(count_pending(&p2), 0);
    }

    #[test]
    fn record_disabled_never_starts_recording_but_still_notifies() {
        let root = temp_root("rec_off");
        let e_s = basis(6);
        let mut p_parts = parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_s)]));
        p_parts.record_enabled = false;
        let mut p = Pipeline::with_parts(p_parts);
        let mut rec = FakeRecorder::new();
        let out = p.handle_trigger(input(10_000_000), Some(&mut rec)).unwrap();
        assert_eq!(out.kind, "stranger_enter");
        assert!(rec.starts.is_empty(), "record.enabled=false 不应启动录像");
        assert!(!rec.recording());
        assert!(!out.video_started);
        assert!(out.video_path.is_none());
        assert!(out.video_error.is_none());
        // 照片+文字通知照常
        assert_eq!(out.enqueued.len(), 1);
        assert_eq!(count_pending(&p), 1);
        let payload = p.outbox().get(out.enqueued[0]).unwrap().unwrap().payload();
        assert!(payload["video_path"].is_null());
        assert!(payload["snapshot_path"].as_str().is_some());
        let ev = rw_core::EventStore::new(p.outbox().db().clone()).get(out.event_id).unwrap().unwrap();
        assert_eq!(ev.video_path, None);
    }

    #[test]
    fn record_start_failure_keeps_photo_notice_without_dangling_video() {
        let root = temp_root("rec_fail");
        let e_s = basis(7);
        let mut p = Pipeline::with_parts(parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_s)])));
        let mut rec = FakeRecorder::new();
        rec.fail_with = Some("ffmpeg 不可用".into());
        let out = p.handle_trigger(input(11_000_000), Some(&mut rec)).unwrap();
        assert_eq!(out.kind, "stranger_enter");
        assert!(rec.starts.is_empty(), "启动失败不该记录成功路径");
        assert!(!rec.recording());
        assert!(!out.video_started);
        assert!(out.video_path.is_none(), "启动失败不得留悬空路径");
        assert_eq!(out.video_error.as_deref(), Some("ffmpeg 不可用"));
        // 照片+文字通知照常发出，且不带不可播路径
        assert_eq!(out.enqueued.len(), 1);
        let payload = p.outbox().get(out.enqueued[0]).unwrap().unwrap().payload();
        assert!(payload["video_path"].is_null());
        assert!(payload["snapshot_path"].as_str().is_some());
        let ev = rw_core::EventStore::new(p.outbox().db().clone()).get(out.event_id).unwrap().unwrap();
        assert_eq!(ev.video_path, None, "事件不得留悬空录像路径");
        assert_eq!(count_pending(&p), 1);
    }

    #[test]
    fn trigger_while_already_recording_does_not_restart_or_attach_new_video() {
        let root = temp_root("rec_busy");
        let (store, _, e_known) = owner_and_known_store();
        let mut p_parts = parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_known)]));
        p_parts.template_store = store;
        let mut p = Pipeline::with_parts(p_parts);
        let mut rec = FakeRecorder::already_recording();
        let out = p.handle_trigger(input(12_000_000), Some(&mut rec)).unwrap();
        assert_eq!(out.kind, "known_enter");
        assert!(rec.starts.is_empty(), "录像进行中不应重复 start");
        assert!(!out.video_started, "本次触发未启动录像");
        assert!(out.video_path.is_none(), "不得给事件挂不存在的 mp4 路径");
        let ev = rw_core::EventStore::new(p.outbox().db().clone()).get(out.event_id).unwrap().unwrap();
        assert_eq!(ev.video_path, None);
        // 通知照常发出（照片+文字）
        assert_eq!(count_pending(&p), 1);
    }

    #[test]
    fn should_start_recording_matrix() {
        assert!(!should_start_recording(true, PersonKind::Owner), "本人只发照片不录像");
        assert!(!should_start_recording(true, PersonKind::Ignored), "Ignored 静默不录");
        assert!(should_start_recording(true, PersonKind::Known));
        assert!(should_start_recording(true, PersonKind::Stranger));
        assert!(should_start_recording(true, PersonKind::Blocked));
        assert!(!should_start_recording(true, PersonKind::Family), "Family 本地留存不录像");
        assert!(should_start_recording(true, PersonKind::Guest), "Guest 录像");
        for k in [PersonKind::Owner, PersonKind::Family, PersonKind::Guest, PersonKind::Known, PersonKind::Stranger, PersonKind::Blocked, PersonKind::Ignored] {
            assert!(!should_start_recording(false, k), "record.enabled=false 任何身份都不录: {k:?}");
        }
    }

    #[test]
    fn known_event_uses_registered_name() {
        let root = temp_root("known");
        let (store, _, e_known) = owner_and_known_store();
        let mut p_parts = parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_known)]));
        p_parts.template_store = store;
        let mut p = Pipeline::with_parts(p_parts);
        let out = p.handle_trigger(input(2_000_000), None).unwrap();
        assert_eq!(out.kind, "known_enter");
        assert_eq!(out.label, "known");
        assert_eq!(out.text, "张三进入房间");
        assert_eq!(out.name.as_deref(), Some("张三"));
        assert_eq!(out.cluster_id, None);
        let ev = rw_core::EventStore::new(p.outbox().db().clone()).get(out.event_id).unwrap().unwrap();
        assert_eq!(ev.name.as_deref(), Some("张三"));
        assert_eq!(count_pending(&p), 1);
    }

    #[test]
    fn stranger_first_and_third_hit_prompt_recorded_once() {
        let root = temp_root("stranger");
        let e_s = basis(5);
        // 第 1 次
        let mut p = Pipeline::with_parts(parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_s.clone())])));
        let out1 = p.handle_trigger(input(3_000_000), None).unwrap();
        assert_eq!(out1.kind, "stranger_enter");
        assert_eq!(out1.label, "stranger");
        assert_eq!(out1.hits, 1);
        assert_eq!(out1.text, "陌生人进入房间（第 1 次出现）");
        assert!(!out1.prompt);
        assert!(out1.prompt_event_id.is_none());
        let cluster_id = rw_core::EventStore::new(p.outbox().db().clone())
            .get(out1.event_id)
            .unwrap()
            .unwrap()
            .cluster_id;
        assert!(cluster_id.is_some(), "陌生人事件应带 cluster_id");

        // 第 2 次（超过 hit_dedup_seconds=30s）
        p.recognizer = Box::new(FakeRecognizer::new(vec![face(e_s.clone())]));
        let out2 = p.handle_trigger(input(3_065_000), None).unwrap();
        assert_eq!(out2.hits, 2);
        assert_eq!(out2.text, "陌生人进入房间（第 2 次出现）");
        assert!(out2.prompt_event_id.is_none());

        // 第 3 次 → prompt
        p.recognizer = Box::new(FakeRecognizer::new(vec![face(e_s.clone())]));
        let out3 = p.handle_trigger(input(3_130_000), None).unwrap();
        assert_eq!(out3.hits, 3);
        assert!(out3.prompt, "第 3 次应 prompt: {}", out3.text);
        assert!(out3.text.contains("这个陌生人已出现 3 次，是否标记身份？"), "{}", out3.text);
        let peid = out3.prompt_event_id.expect("应另记 prompt 事件");
        assert_eq!(count_events(&p, "stranger_mark_prompt"), 1);
        let pe = rw_core::EventStore::new(p.outbox().db().clone()).get(peid).unwrap().unwrap();
        assert_eq!(pe.kind, "stranger_mark_prompt");
        assert_eq!(pe.cluster_id, cluster_id);

        // 幂等：同一提示输出再落一次，prompt 事件仍只有一条
        let cu = ClusterUpdate { cluster_id: cluster_id.unwrap(), person_id: cluster_id.unwrap(), created: false, counted: false, hits: 3, prompt: true, score: 0.9 };
        let sig = EnterSignal {
            ts_ms: 3_130_000,
            kind: PersonKind::Stranger,
            name: None,
            cluster: Some(&cu),
            hits: 3,
            person_id: Some(cu.person_id),
            snapshot_path: None,
            video_path: None,
        };
        let pol = compose_enter(&sig);
        let (_eid, peid2, _) = p.persist_output(&pol, 3_130_000, None, None).unwrap();
        assert!(peid2.is_none(), "prompt 事件不得重复落库");
        assert_eq!(count_events(&p, "stranger_mark_prompt"), 1);
        // 3 次出现各入队 1 条（prompt 主事件 dedup_key=stranger_mark_prompt:<cluster>）；
        // 重复 persist 的主事件 dedup_key 已存在不入队，prompt 事件也不重复落库
        assert_eq!(count_pending(&p), 3, "重复 persist 不应再入队");
    }

    #[test]
    fn persist_output_filters_events_false_and_video_notice_respects_wecom_events() {
        let root = temp_root("events_filter");
        let mut pt = parts(&root, false, "alert", FakeRecognizer::new(vec![]));
        pt.notify.channels = Some(vec!["wecom_bot".into(), "webhook".into()]);
        pt.notify.wecom_bot.events = false;
        pt.notify.webhook.events = true;
        let mut p = Pipeline::with_parts(pt);

        let sig1 = EnterSignal {
            ts_ms: 1_000_000, kind: PersonKind::Stranger, name: None, cluster: None,
            hits: 1, person_id: None, snapshot_path: None, video_path: None,
        };
        let pol1 = compose_enter(&sig1);
        let (eid1, _, enq1) = p.persist_output(&pol1, 1_000_000, None, None).unwrap();
        assert_eq!(enq1.len(), 1, "只向 events=true 的 webhook 入队: {enq1:?}");
        assert_eq!(p.outbox().get(enq1[0]).unwrap().unwrap().channel, "webhook");
        assert_eq!(p.outbox().len_pending().unwrap(), 1);
        assert!(rw_core::EventStore::new(p.outbox().db().clone()).get(eid1).unwrap().is_some(), "事件照常落库");

        // 两个渠道 events 全 false：事件仍落库但 outbox 不增
        let mut nc = p.notify.clone();
        nc.webhook.events = false;
        p.set_notify(nc);
        let sig2 = EnterSignal { ts_ms: 2_000_000, kind: PersonKind::Stranger, name: None, cluster: None, hits: 1, person_id: None, snapshot_path: None, video_path: None };
        let pol2 = compose_enter(&sig2);
        let (eid2, _, enq2) = p.persist_output(&pol2, 2_000_000, None, None).unwrap();
        assert!(enq2.is_empty(), "events 全 false 时 enqueued 为空: {enq2:?}");
        assert_eq!(p.outbox().len_pending().unwrap(), 1, "pending 数不增");
        assert!(rw_core::EventStore::new(p.outbox().db().clone()).get(eid2).unwrap().is_some(), "本地事件仍落库");

        // wecom events=false 时视频通知不入队；开启时入队且文案不含“已压缩”
        let dir = root.join("v");
        fs::create_dir_all(&dir).unwrap();
        let mp4 = dir.join("090000.mp4");
        fs::write(&mp4, b"video-bytes").unwrap();
        assert_eq!(p.enqueue_video_notice(&mp4, 3_000_000).unwrap(), None, "wecom events=false 不推视频");
        let mut nc2 = p.notify.clone();
        nc2.wecom_bot.events = true;
        p.set_notify(nc2);
        let vid = p.enqueue_video_notice(&mp4, 3_000_000).unwrap().expect("events=true 恢复入队");
        let vt = p.outbox().get(vid).unwrap().unwrap().payload()["text"].as_str().unwrap_or("").to_string();
        assert!(!vt.contains("已压缩"), "视频文案不得含已压缩: {vt}");
    }

    fn write_templates(path: &Path, items: &[(&str, &str, &str, Embedding)]) {
        let entries: Vec<serde_json::Value> = items
            .iter()
            .map(|(kind, name, variant, e)| {
                serde_json::json!({"name": name, "kind": kind, "variant": variant, "emb": e.0.to_vec()})
            })
            .collect();
        fs::write(path, serde_json::json!({ "templates": entries }).to_string()).unwrap();
    }

    #[test]
    fn templates_hot_reload_picks_up_new_mark_without_restart() {
        let root = temp_root("hotreload");
        let tpl = root.join("data/identity/templates.json");
        fs::create_dir_all(tpl.parent().unwrap()).unwrap();
        let e_owner = basis(0);
        let e_new = basis(9);
        write_templates(&tpl, &[("owner", "Alec", "base", e_owner.clone())]);
        let mut p_parts = parts(
            &root,
            false,
            "alert",
            FakeRecognizer::new(vec![face(e_new.clone()), face(e_new.clone()), face(e_new.clone())]),
        );
        p_parts.template_store = load_template_store(&tpl).unwrap();
        p_parts.template_store_path = Some(tpl.clone());
        let mut p = Pipeline::with_parts(p_parts);

        // 第一次：这张脸还不在模板库里 → 陌生人
        let o1 = p.handle_trigger(input(1_000_000), None).unwrap();
        assert_eq!(o1.kind, "stranger_enter", "{}", o1.text);
        assert!(o1.template_error.is_none());

        // 运行中人工标记「新朋友」（写 templates.json）：不重建 Pipeline，下次触发即认出
        write_templates(
            &tpl,
            &[("owner", "Alec", "base", e_owner.clone()), ("known", "新朋友", "mark_0_0", e_new.clone())],
        );
        let o2 = p.handle_trigger(input(20_000_000), None).unwrap();
        assert_eq!(o2.kind, "known_enter", "热重载后应按新模板认出: {}", o2.text);
        assert_eq!(o2.label, "known");
        assert_eq!(o2.text, "新朋友进入房间");
        assert!(o2.template_error.is_none());

        // 再把它标成本人（写 kind=owner 模板）：同样热生效
        write_templates(
            &tpl,
            &[
                ("owner", "Alec", "base", e_new.clone()),
                ("known", "新朋友", "mark_0_0", e_owner.clone()),
                ("known", "占位", "mark_0_1", basis(11)),
            ],
        );
        let o3 = p.handle_trigger(input(40_000_000), None).unwrap();
        assert_eq!(o3.kind, "owner_enter", "{}", o3.text);
        assert_eq!(o3.label, "owner");
        assert_eq!(o3.text, "本人进入房间");
        assert!(o3.template_error.is_none());
    }

    #[test]
    fn templates_hot_reload_failure_keeps_old_store_and_retries() {
        let root = temp_root("hotreload_bad");
        let tpl = root.join("data/identity/templates.json");
        fs::create_dir_all(tpl.parent().unwrap()).unwrap();
        let e_owner = basis(0);
        let e_known = basis(12);
        write_templates(&tpl, &[("owner", "Alec", "base", e_owner.clone())]);
        let mut p_parts = parts(
            &root,
            false,
            "alert",
            FakeRecognizer::new(vec![face(e_owner.clone()), face(e_owner.clone()), face(e_known.clone())]),
        );
        p_parts.template_store = load_template_store(&tpl).unwrap();
        p_parts.template_store_path = Some(tpl.clone());
        let mut p = Pipeline::with_parts(p_parts);

        let o1 = p.handle_trigger(input(1_000_000), None).unwrap();
        assert_eq!(o1.kind, "owner_enter");
        assert!(o1.template_error.is_none());

        // 文件被写坏：不 panic、不阻断触发，沿用旧模板库（本人仍被认出），并把错误带回
        fs::write(&tpl, b"{ this is not json").unwrap();
        let o2 = p.handle_trigger(input(20_000_000), None).unwrap();
        assert_eq!(o2.kind, "owner_enter", "损坏时沿用旧模板库: {}", o2.text);
        assert!(o2.template_error.is_some(), "应带回热重载错误信息");
        assert_eq!(count_pending(&p), 2, "触发与通知都不被阻断");

        // 文件修好（追加 known 模板）：下次触发重试成功并热生效
        write_templates(
            &tpl,
            &[("owner", "Alec", "base", e_owner.clone()), ("known", "老王", "mark_0_0", e_known.clone())],
        );
        let o3 = p.handle_trigger(input(40_000_000), None).unwrap();
        assert_eq!(o3.kind, "known_enter", "{}", o3.text);
        assert_eq!(o3.text, "老王进入房间");
        assert!(o3.template_error.is_none());
    }

    #[test]
    fn dry_run_writes_events_but_never_enqueues() {
        let root = temp_root("dryrun");
        let (store, e_owner, _) = owner_and_known_store();
        let mut p_parts = parts(&root, true, "alert", FakeRecognizer::new(vec![face(e_owner)]));
        p_parts.template_store = store;
        let mut p = Pipeline::with_parts(p_parts);
        let out = p.handle_trigger(input(4_000_000), None).unwrap();
        assert!(out.dry_run);
        assert!(out.enqueued.is_empty());
        assert_eq!(out.kind, "owner_enter");
        assert_eq!(count_pending(&p), 0, "dry-run 不入队");
        let ev = rw_core::EventStore::new(p.outbox().db().clone()).get(out.event_id).unwrap().unwrap();
        assert_eq!(ev.kind, "owner_enter");
        assert!(out.jpg_path.exists());
    }

    #[test]
    fn no_face_unknown_policy_alert_vs_ignore() {
        let root = temp_root("noface");
        // alert → 当陌生人报
        let mut p1 = Pipeline::with_parts(parts(&root, false, "alert", FakeRecognizer::new(vec![Ok(None)])));
        let o1 = p1.handle_trigger(input(5_000_000), None).unwrap();
        assert_eq!(o1.kind, "stranger_enter");
        assert_eq!(o1.hits, 1);
        assert_eq!(count_pending(&p1), 1);
        // ignore → 已忽略人物静默（只落事件不入队）
        let mut p2 = Pipeline::with_parts(parts(&root, false, "ignore", FakeRecognizer::new(vec![Ok(None)])));
        let o2 = p2.handle_trigger(input(5_100_000), None).unwrap();
        assert_eq!(o2.kind, "ignored_enter");
        assert_eq!(o2.label, "ignored");
        assert!(o2.enqueued.is_empty());
        assert_eq!(count_pending(&p2), 0);
        assert!(rw_core::EventStore::new(p2.outbox().db().clone()).get(o2.event_id).unwrap().is_some());
        // 识别报错 → 降级按 unknown_policy（alert）处理并带回错误信息
        let mut p3 = Pipeline::with_parts(parts(&root, false, "alert", FakeRecognizer::new(vec![Err("ort boom".into())])));
        let o3 = p3.handle_trigger(input(5_200_000), None).unwrap();
        assert_eq!(o3.kind, "stranger_enter");
        assert_eq!(o3.recognition_error.as_deref(), Some("ort boom"));
    }

    #[test]
    fn multi_channel_fanout_keeps_single_event_row() {
        let root = temp_root("fanout");
        let (store, e_owner, _) = owner_and_known_store();
        let mut p_parts = parts(&root, false, "alert", FakeRecognizer::new(vec![face(e_owner)]));
        p_parts.template_store = store;
        p_parts.notify.channels = Some(vec!["wecom_bot".into(), "webhook".into()]);
        let mut p = Pipeline::with_parts(p_parts);
        let out = p.handle_trigger(input(6_000_000), None).unwrap();
        assert_eq!(out.enqueued.len(), 2, "两渠道各一条 outbox");
        assert_eq!(count_pending(&p), 2);
        assert_eq!(count_events(&p, "owner_enter"), 1, "多渠道不得重复写事件");
        let items = p.outbox().list_all(10).unwrap();
        let chans: Vec<&str> = items.iter().map(|i| i.channel.as_str()).collect();
        assert!(chans.contains(&"wecom_bot") && chans.contains(&"webhook"));
        let payload = items[0].payload();
        assert_eq!(payload["text"].as_str(), Some("本人进入房间"));
        assert!(payload["snapshot_path"].as_str().unwrap().ends_with(".jpg"));
    }

    /// 与 owner 模板 basis(0) 余弦为 `sim`、与 known 模板 basis(1) 正交的单位向量。
    fn emb_with_cosine_to_basis0(sim: f32) -> Embedding {
        let mut v = [0f32; EMBED_DIM];
        v[0] = sim;
        v[7] = (1.0 - sim * sim).sqrt();
        Embedding(v).l2_normalized()
    }

    #[test]
    fn uncertain_owner_match_enters_stranger_cluster_and_records() {
        let root = temp_root("uncertain_owner_stranger");
        let (store, e_owner, _) = owner_and_known_store();
        let mut p_parts = parts(
            &root,
            false,
            "alert",
            FakeRecognizer::new(vec![
                face(emb_with_cosine_to_basis0(0.36)),
                face(emb_with_cosine_to_basis0(0.36)),
            ]),
        );
        let lo = p_parts.vision_cfg.thresholds.low;
        let hi = p_parts.vision_cfg.thresholds.high;
        assert!((lo..hi).contains(&0.36), "测试向量余弦必须落在 [{lo}, {hi})");
        let cos = emb_with_cosine_to_basis0(0.36).cosine(&e_owner);
        assert!((lo..hi).contains(&cos), "实际余弦 {cos} 不在 [{lo}, {hi})");
        p_parts.template_store = store;
        let mut p = Pipeline::with_parts(p_parts);

        let mut rec = FakeRecorder::new();
        let out1 = p.handle_trigger(input(1_000_000), Some(&mut rec)).unwrap();
        assert_ne!(out1.label, "owner", "低置信匹配不得判成本人: {}", out1.text);
        assert_eq!(out1.kind, "stranger_enter", "Uncertain 必须落为陌生人事件: {}", out1.text);
        assert!(out1.cluster_id.is_some(), "Uncertain 必须进入陌生人聚类");
        assert_eq!(out1.hits, 1, "首次陌生人聚类 hits 应为 1");
        assert!(out1.video_started, "陌生人 Uncertain 不应因 Owner 跳过录像");
        assert_eq!(rec.starts.len(), 1, "FakeRecorder.start 应被调用一次");
        assert_eq!(count_events(&p, "owner_enter"), 0, "不得产生 owner_enter 事件");

        // 超过 hit_dedup_seconds=30s 后再次触发：同一陌生人簇 hits 正常累计
        let mut rec2 = FakeRecorder::new();
        let out2 = p.handle_trigger(input(1_031_000), Some(&mut rec2)).unwrap();
        assert_eq!(out2.kind, "stranger_enter");
        assert_eq!(out2.cluster_id, out1.cluster_id, "同一陌生人 embedding 应落入同一簇");
        assert_eq!(out2.hits, 2, "陌生人簇 hits 应正常累计");
        assert!(out2.video_started);
        assert_eq!(count_events(&p, "stranger_enter"), 2);
        assert_eq!(count_events(&p, "owner_enter"), 0);
    }

    #[test]
    fn multi_frame_aggregation_isolated_per_template_in_pipeline() {
        let root = temp_root("agg_key_isolation");
        let mut store = TemplateStore::new();
        let ea = basis(20);
        store.add("甲", PersonKind::Known, ea.clone(), "base");
        store.add("乙", PersonKind::Known, basis(21), "base");
        // 第二帧对「乙」的余弦仅 0.20（< low=0.30），但全局混算会被「甲」的 1.0 抬到 >= high。
        let mut vb = [0f32; EMBED_DIM];
        vb[21] = 0.20;
        vb[22] = (1.0 - 0.20f32 * 0.20).sqrt();
        let eb = Embedding(vb).l2_normalized();
        assert!(eb.cosine(&basis(21)) < 0.30, "乙自身相似度必须低于 low");
        assert!(eb.cosine(&ea).abs() < 0.05, "乙与甲模板近似正交");

        let mut p_parts = parts(
            &root,
            false,
            "alert",
            FakeRecognizer::new(vec![face(ea), face(eb)]),
        );
        p_parts.template_store = store;
        let mut p = Pipeline::with_parts(p_parts);

        let o1 = p.handle_trigger(input(2_000_000), None).unwrap();
        assert_eq!(o1.kind, "known_enter", "甲 1.0 高分应高置信命中甲模板");
        let o2 = p.handle_trigger(input(2_001_000), None).unwrap();
        assert_eq!(o2.kind, "stranger_enter", "乙的低分不得被甲的高分聚合抬升为 Match: {}", o2.text);
        assert_eq!(o2.name, None, "低置信乙不得继承模板姓名");
    }

    #[test]
    fn t4_family_guest_pipeline_matrix_and_voice_identity() {
        // Family 模板命中：本地事件 family_enter、不录像、不推送
        let root_f = temp_root("t4_fam");
        let mut sf = TemplateStore::new();
        let ef = basis(11);
        sf.add("妈妈", PersonKind::Family, ef.clone(), "base");
        let mut pf = parts(&root_f, false, "alert", FakeRecognizer::new(vec![face(ef.clone())]));
        pf.template_store = sf;
        pf.notify.channels = Some(vec!["wecom_bot".into()]);
        pf.notify.wecom_bot.events = true;
        let mut p1 = Pipeline::with_parts(pf);
        let mut rec1 = FakeRecorder::new();
        let of = p1.handle_trigger(input(20_000_000), Some(&mut rec1)).unwrap();
        assert_eq!(of.kind, "family_enter");
        assert_eq!(of.label, "family");
        assert_eq!(of.text, "妈妈（家人）进入房间");
        assert!(!of.video_started && rec1.starts.is_empty(), "Family 不录像");
        assert!(of.enqueued.is_empty(), "Family suppressed 不入队");
        assert_eq!(count_pending(&p1), 0);
        assert_eq!(count_events(&p1, "family_enter"), 1, "Family 仍落本地事件");

        // Guest 模板命中：guest_enter、录像、入队推送
        let root_g = temp_root("t4_guest");
        let mut sg = TemplateStore::new();
        let eg = basis(12);
        sg.add("小陈", PersonKind::Guest, eg.clone(), "base");
        let mut pg = parts(&root_g, false, "alert", FakeRecognizer::new(vec![face(eg.clone())]));
        pg.template_store = sg;
        pg.notify.channels = Some(vec!["wecom_bot".into()]);
        pg.notify.wecom_bot.events = true;
        let mut p2 = Pipeline::with_parts(pg);
        let mut rec2 = FakeRecorder::new();
        let og = p2.handle_trigger(input(20_100_000), Some(&mut rec2)).unwrap();
        assert_eq!(og.kind, "guest_enter");
        assert_eq!(og.label, "guest");
        assert_eq!(og.text, "小陈（访客）进入房间");
        assert_eq!(og.name.as_deref(), Some("小陈"));
        assert!(og.video_started && !rec2.starts.is_empty(), "Guest 录像");
        assert!(!og.enqueued.is_empty() && count_pending(&p2) == 1, "Guest 入队推送");

        // Owner 模板命中：不录像但推照片，o.name 仍为 None，voice_identity_name 回退模板名
        let root_o = temp_root("t4_owner_seam");
        let mut so = TemplateStore::new();
        let eo = basis(13);
        so.add("爸爸", PersonKind::Owner, eo.clone(), "base");
        let mut po = parts(&root_o, false, "alert", FakeRecognizer::new(vec![face(eo.clone())]));
        po.template_store = so;
        po.notify.channels = Some(vec!["wecom_bot".into()]);
        po.notify.wecom_bot.events = true;
        let mut p3 = Pipeline::with_parts(po);
        let mut rec3 = FakeRecorder::new();
        let oo = p3.handle_trigger(input(20_200_000), Some(&mut rec3)).unwrap();
        assert_eq!(oo.kind, "owner_enter");
        assert_eq!(oo.name, None, "Owner outcome.name 保持 None 契约");
        assert!(!oo.video_started, "Owner 不录像");
        assert!(!oo.enqueued.is_empty(), "Owner 推照片文字入队非空");
        let vname = p3.voice_identity_name(&oo);
        assert_eq!(vname.as_deref(), Some("爸爸"), "voice_identity_name 应回退 owner 模板名");

        let mut app = rw_core::AppConfig::default();
        app.voice = Some(serde_yaml::from_str(r#"enabled: true
text: 全局默认
rules:
  - name: 爸爸
    kind: owner
    text: '欢迎{name}'
    enabled: true
"#).unwrap());
        let vcfg = rw_aux::voice::VoiceConfig::from_app_config(&app);
        let vd = rw_aux::voice::resolve_voice_decision(&vcfg, &rw_aux::voice::VoiceIdentity {
            kind: &oo.kind, name: vname.as_deref(), cluster_id: oo.cluster_id, hits: oo.hits as u64,
        });
        assert!(vd.enabled && vd.text == "欢迎爸爸", "专属姓名规则应命中并渲染真名: {:?}", vd);
    }

    #[test]
    fn t4_voice_identity_name_cluster_fallback() {
        let root = temp_root("t4_vc_cluster");
        let mut p = Pipeline::with_parts(parts(&root, false, "alert", FakeRecognizer::new(vec![])));
        // 直接构造一个 cluster outcome：DB 中名字覆盖走聚类的亲友卡
        let u = p.stranger.observe(
            &basis(30),
            ObserveMeta { quality: 0.8, source: "test".into(), face_path: None },
            50_000,
        ).unwrap();
        p.stranger.name_person_as(u.person_id, "family", "小姨妈").unwrap();
        let fake_out = PipelineOutcome {
            jpg_path: root.join("x.jpg"), video_path: None, event_id: 1, kind: "family_enter".into(),
            name: None, cluster_id: Some(u.cluster_id), label: "family".into(), text: String::new(),
            hits: 1, prompt: false, prompt_event_id: None, enqueued: Vec::new(), dry_run: false,
            video_started: false, video_error: None, template_error: None, recognition_error: None, face_detected: true,
        };
        assert_eq!(p.voice_identity_name(&fake_out).as_deref(), Some("小姨妈"));
        // o.name 非空时优先
        let named_out = PipelineOutcome { name: Some("显式名".into()), ..fake_out };
        assert_eq!(p.voice_identity_name(&named_out).as_deref(), Some("显式名"));
    }
}
