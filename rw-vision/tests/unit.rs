//! 离线单测：prepare / quality / align / matcher / cluster / config（不需要 ONNX 运行时）

use std::path::Path;
use image::{Rgb, RgbImage};
use rw_vision::*;

// ---------- helpers ----------

fn gradient_image(w: u32, h: u32, peak: u8) -> RgbImage {
    let mut img = RgbImage::new(w, h);
    for (x, _y, p) in img.enumerate_pixels_mut() {
        let v = ((x as f32) / (w as f32) * peak as f32) as u8;
        *p = Rgb([v, v, v]);
    }
    img
}

fn textured_roi(w: u32, h: u32, base: u8) -> RgbImage {
    let mut img = RgbImage::new(w, h);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let t = if (x + y) % 2 == 0 { 40u8 } else { 0u8 };
        let v = base.saturating_add(t);
        *p = Rgb([v, v.saturating_sub(3), v.saturating_sub(6)]);
    }
    img
}

fn one_hot(i: usize) -> Embedding {
    let mut v = [0f32; EMBED_DIM];
    v[i] = 1.0;
    Embedding(v)
}

fn emb2(x: f32, y: f32) -> Embedding {
    let mut v = [0f32; EMBED_DIM];
    v[0] = x;
    v[1] = y;
    Embedding(v).l2_normalized()
}

fn frontal_lm(cx: f32, cy: f32, s: f32) -> [[f32; 2]; 5] {
    [
        [cx - 0.30 * s, cy - 0.15 * s],
        [cx + 0.30 * s, cy - 0.15 * s],
        [cx, cy + 0.05 * s],
        [cx - 0.20 * s, cy + 0.25 * s],
        [cx + 0.20 * s, cy + 0.25 * s],
    ]
}

fn hit(score: f32, bbox: [f32; 4], lm: [[f32; 2]; 5]) -> FaceHit {
    FaceHit { bbox, det_score: score, landmarks: lm }
}

fn ccfg(th: f32, prompt: u32, dedup_ms: i64) -> ClusterConfig {
    ClusterConfig { cluster_threshold: th, prompt_after_hits: prompt, hit_dedup_ms: dedup_ms }
}

fn meta(q: f32) -> ObserveMeta {
    ObserveMeta { quality: q, source: "test".into(), face_path: None }
}

// ---------- config ----------

#[test]
fn config_defaults_match_plan() {
    let d = VisionConfig::default();
    assert_eq!(d.thresholds.high, 0.42);
    assert_eq!(d.thresholds.low, 0.30);
    assert_eq!(d.thresholds.cluster, 0.50);
    assert_eq!(d.quality.min_det, 0.65);
    assert_eq!(d.quality.min_face_px, 48.0);
    assert_eq!(d.quality.min_blur, 80.0);
    assert_eq!(d.quality.luma, [0.18, 0.90]);
    assert_eq!(d.quality.yaw, 40.0);
    assert_eq!(d.quality.pitch, 30.0);
    assert_eq!(d.low_light.target_luma, 0.45);
    assert_eq!(d.low_light.max_gain, 3.0);
    assert_eq!(d.multi_frame.window_ms, 2500);
    assert_eq!(d.multi_frame.top_k, 3);
    assert_eq!(d.stranger.prompt_after_hits, 3);
    assert_eq!(d.stranger.hit_dedup_seconds, 30);
    assert_eq!(d.models.tier, "auto");
}

#[test]
fn config_yaml_override_keeps_other_defaults() {
    let v = VisionConfig::from_yaml_str(
        r#"
vision:
  thresholds:
    high: 0.55
"#,
    )
    .unwrap();
    assert_eq!(v.thresholds.high, 0.55);
    assert_eq!(v.thresholds.low, 0.30);
    assert_eq!(v.models.det, "models/det_10g.onnx");
}

#[test]
fn config_file_in_crate_parses() {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.yaml");
    let v = VisionConfig::from_file(&p).unwrap();
    assert_eq!(v.thresholds.high, 0.42);
    assert_eq!(v.quality.luma, [0.18, 0.90]);
    assert_eq!(v.detect.input_size, 640);
}

// ---------- prepare ----------

#[test]
fn prepare_noop_when_disabled() {
    let cfg = LowLightConfig { enabled: false, ..LowLightConfig::default() };
    let img = gradient_image(32, 32, 40);
    let out = enhance_low_light(&img, &cfg);
    assert_eq!(img.as_raw(), out.as_raw());
}

#[test]
fn prepare_brightens_dark_frame() {
    let cfg = LowLightConfig::default();
    let img = gradient_image(64, 64, 60);
    let before = mean_luma(&img);
    let out = enhance_low_light(&img, &cfg);
    let after = mean_luma(&out);
    assert_eq!(out.dimensions(), img.dimensions());
    assert!(before < 0.2, "sanity before={before}");
    assert!(after > before + 0.08, "before={before} after={after}");
    assert!(after <= 0.90, "overexposed after={after}");
}

#[test]
fn prepare_very_dark_frame_still_increases_luma_without_blowout() {
    let cfg = LowLightConfig::default();
    let img = gradient_image(64, 64, 20);
    let out = enhance_low_light(&img, &cfg);
    let after = mean_luma(&out);
    assert!(after > mean_luma(&img));
    assert!(after <= 0.90, "after={after}");
}

#[test]
fn gamma_below_one_brightens_and_one_is_identity() {
    let img = RgbImage::from_pixel(8, 8, Rgb([128, 100, 60]));
    let bright = gamma_adjust(&img, 0.55);
    assert!(bright.get_pixel(0, 0)[0] > 150);
    let id = gamma_adjust(&img, 1.0);
    assert_eq!(id.as_raw(), img.as_raw());
}

// ---------- quality ----------

fn qcfg() -> QualityConfig {
    QualityConfig::default()
}

#[test]
fn quality_passes_good_frontal_face() {
    let orig = textured_roi(200, 200, 50);
    let enh = textured_roi(200, 200, 50);
    let h = hit(0.90, [50.0, 40.0, 130.0, 130.0], frontal_lm(90.0, 85.0, 80.0));
    let r = assess(&orig, &enh, &h, &qcfg());
    assert!(r.passed, "reasons={:?} report={:?}", r.reasons, r);
    assert_eq!(r.face_side_px, 80.0);
    assert!(r.yaw.abs() < 1.0, "yaw={}", r.yaw);
    assert!(r.pitch.abs() < 1.0, "pitch={}", r.pitch);
    assert!(r.blur >= 80.0, "blur={}", r.blur);
    assert!(r.luma_mean > 0.18 && r.luma_mean < 0.90);
}

#[test]
fn quality_rejects_low_det_score_boundary() {
    let orig = textured_roi(200, 200, 50);
    let h_ok = hit(0.65, [50.0, 40.0, 130.0, 130.0], frontal_lm(90.0, 85.0, 80.0));
    assert!(assess(&orig, &orig, &h_ok, &qcfg()).passed, "== min_det 应通过");
    let h_bad = hit(0.60, [50.0, 40.0, 130.0, 130.0], frontal_lm(90.0, 85.0, 80.0));
    let r = assess(&orig, &orig, &h_bad, &qcfg());
    assert!(!r.passed);
    assert!(r.reasons.contains(&"det_score".to_string()));
}

#[test]
fn quality_rejects_small_face() {
    let orig = textured_roi(200, 200, 50);
    let h = hit(0.9, [60.0, 60.0, 90.0, 108.0], frontal_lm(75.0, 84.0, 48.0));
    let r = assess(&orig, &orig, &h, &qcfg());
    assert!(!r.passed);
    assert!(r.reasons.contains(&"face_side_px".to_string()), "reasons={:?}", r.reasons);
    let h48 = hit(0.9, [60.0, 60.0, 108.0, 108.0], frontal_lm(84.0, 84.0, 80.0));
    let r2 = assess(&orig, &orig, &h48, &qcfg());
    assert!(!r2.reasons.contains(&"face_side_px".to_string()), "reasons={:?}", r2.reasons);
}

#[test]
fn quality_rejects_dark_and_blurry() {
    let dark = textured_roi(200, 200, 5);
    let h = hit(0.9, [50.0, 40.0, 130.0, 130.0], frontal_lm(90.0, 85.0, 80.0));
    let r = assess(&dark, &dark, &h, &qcfg());
    assert!(!r.passed && r.reasons.contains(&"luma".to_string()), "reasons={:?}", r.reasons);
    let flat = RgbImage::from_pixel(200, 200, Rgb([70, 66, 60]));
    let r2 = assess(&flat, &flat, &h, &qcfg());
    assert!(!r2.passed && r2.reasons.contains(&"blur".to_string()), "reasons={:?}", r2.reasons);
}

#[test]
fn quality_rejects_yaw_pitch_and_bad_landmarks() {
    let orig = textured_roi(200, 200, 50);
    let mut lm_yaw = frontal_lm(90.0, 85.0, 80.0);
    lm_yaw[2][0] += 25.0; // 左右转头
    let r = assess(&orig, &orig, &hit(0.9, [50.0, 40.0, 130.0, 130.0], lm_yaw), &qcfg());
    assert!(!r.passed && r.reasons.contains(&"yaw".to_string()), "yaw={} reasons={:?}", r.yaw, r.reasons);

    let mut lm_pitch = frontal_lm(90.0, 85.0, 80.0);
    lm_pitch[2][1] += 17.0; // 低头
    let r = assess(&orig, &orig, &hit(0.9, [50.0, 40.0, 130.0, 130.0], lm_pitch), &qcfg());
    assert!(!r.passed && r.reasons.contains(&"pitch".to_string()), "pitch={} reasons={:?}", r.pitch, r.reasons);

    let mut lm_nan = frontal_lm(90.0, 85.0, 80.0);
    lm_nan[0][0] = f32::NAN;
    let r = assess(&orig, &orig, &hit(0.9, [50.0, 40.0, 130.0, 130.0], lm_nan), &qcfg());
    assert!(!r.passed && !r.landmarks_ok && r.reasons.contains(&"landmarks".to_string()));
}

// ---------- align ----------

#[test]
fn align_identity_when_landmarks_equal_template() {
    let mut img = RgbImage::new(112, 112);
    for (x, y, p) in img.enumerate_pixels_mut() {
        *p = Rgb([(x * 2 % 200) as u8, (y * 2 % 200) as u8, ((x + y) % 180) as u8]);
    }
    let a = align_face(&img, &ARCFACE_TEMPLATE).expect("align");
    assert_eq!((a.width, a.height), (112, 112));
    for y in [10u32, 40, 56, 90, 110] {
        for x in [10u32, 38, 70, 90, 111] {
            let e = img.get_pixel(x, y).0;
            let g = a.pixel(x, y);
            for c in 0..3 {
                assert!((e[c] as i32 - g[c] as i32).abs() <= 1, "px({x},{y}) e={:?} g={:?}", e, g);
            }
        }
    }
}

#[test]
fn align_recovers_scaled_shifted_landmarks() {
    let mut img = RgbImage::new(448, 448);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let v = ((x as f32 / 448.0) * 120.0 + (y as f32 / 448.0) * 80.0 + 20.0) as u8;
        *p = Rgb([v, v, v]);
    }
    let mut lm = [[0f32; 2]; 5];
    for i in 0..5 {
        lm[i] = [ARCFACE_TEMPLATE[i][0] * 4.0 + 40.0, ARCFACE_TEMPLATE[i][1] * 4.0 + 16.0];
    }
    let a = align_face(&img, &lm).unwrap();
    for (u, v) in [(38u32, 52u32), (56, 72), (73, 51), (90, 100)] {
        let exp = ((u as f32 * 4.0 + 40.0) as f32 / 448.0 * 120.0 + (v as f32 * 4.0 + 16.0) / 448.0 * 80.0 + 20.0) as i32;
        let got = a.pixel(u, v)[0] as i32;
        assert!((exp - got).abs() <= 3, "({u},{v}) exp={exp} got={got}");
    }
}

#[test]
fn aligned_face_gamma_and_solid() {
    let a = AlignedFace::solid(112, 112, [100, 120, 140]);
    assert_eq!(a.pixel(0, 0), [100, 120, 140]);
    let g = a.gamma(0.55);
    assert!(g.pixel(0, 0)[0] > 130);
    assert_eq!(a.gamma(1.0), a);
}

// ---------- matcher ----------

#[test]
fn embedding_cosine_basics() {
    let e0 = one_hot(0);
    let e1 = one_hot(1);
    assert!((e0.cosine(&e0) - 1.0).abs() < 1e-5);
    assert!(e0.cosine(&e1).abs() < 1e-5);
    let mut neg = [0f32; EMBED_DIM];
    neg[0] = -1.0;
    assert!((e0.cosine(&Embedding(neg)) + 1.0).abs() < 1e-5);
    let un = { let mut v = [0f32; EMBED_DIM]; v[3] = 2.0; Embedding(v) };
    assert!((un.norm() - 2.0).abs() < 1e-5);
    let n = un.l2_normalized();
    assert!((n.norm() - 1.0).abs() < 1e-5);
}

#[test]
fn decide_boundaries() {
    assert_eq!(decide(0.42, 0.42, 0.30), Decision::Match);
    assert_eq!(decide(0.4199, 0.42, 0.30), Decision::Uncertain);
    assert_eq!(decide(0.30, 0.42, 0.30), Decision::Uncertain);
    assert_eq!(decide(0.2999, 0.42, 0.30), Decision::Stranger);
}

#[test]
fn template_store_best_match_and_decide() {
    let mut store = TemplateStore::new();
    store.add("Alec", PersonKind::Owner, one_hot(0), "base");
    store.add("Alec", PersonKind::Owner, emb2(1.0, 0.1), "gamma_0.55");
    store.add("Mom", PersonKind::Known, one_hot(2), "base");
    let q = emb2(1.0, 0.05);
    let (name, kind, sim) = store.best_match(&q).unwrap();
    assert_eq!(name, "Alec");
    assert_eq!(kind, PersonKind::Owner);
    assert!(sim > 0.9, "sim={sim}");
    let (dec, best) = store.decide(&q, 0.42, 0.30);
    assert_eq!(dec, Decision::Match);
    assert!(best.is_some());
    let far = one_hot(5);
    assert_eq!(store.decide(&far, 0.42, 0.30), (Decision::Stranger, None));

    let mid = emb2(0.27, 0.963);
    let (dec2, best2) = store.decide(&mid, 0.42, 0.30);
    assert_eq!(dec2, Decision::Uncertain, "sim={:?}", best2.map(|b| b.2));
    let s = best2.unwrap().2;
    assert!(s >= 0.30 && s < 0.42, "sim={s}");
}

#[test]
fn multiframe_topk_mean_and_window() {
    let mut agg = MultiFrameAggregator::new(2500, 3);
    agg.observe(0, 0.90);
    agg.observe(1000, 0.35);
    agg.observe(1500, 0.40);
    agg.observe(2000, 0.38);
    agg.observe(2400, 0.20);
    let mean = agg.resolve(2600).unwrap();
    let exp = (0.40 + 0.38 + 0.35) / 3.0;
    assert!((mean - exp).abs() < 1e-4, "mean={mean} exp={exp}");
    assert!(agg.resolve(10_000).is_none());
    let empty = MultiFrameAggregator::new(2500, 3);
    assert!(empty.resolve(0).is_none());
}

// ---------- cluster ----------

#[test]
fn cluster_prompts_once_after_three_hits() {
    let mut idx = StrangerIndex::open_in_memory(ccfg(0.5, 3, 30_000)).unwrap();
    let e = one_hot(0);
    let u1 = idx.observe(&e, meta(0.8), 0).unwrap();
    assert!(u1.created && u1.counted && !u1.prompt);
    assert_eq!(u1.hits, 1);
    let u2 = idx.observe(&e, meta(0.8), 35_000).unwrap();
    assert!(!u2.created && u2.counted && !u2.prompt);
    assert_eq!((u2.cluster_id, u2.person_id, u2.hits), (u1.cluster_id, u1.person_id, 2));
    let u3 = idx.observe(&e, meta(0.8), 70_000).unwrap();
    assert_eq!(u3.hits, 3);
    assert!(u3.prompt, "第 3 次应提醒");
    let u4 = idx.observe(&e, meta(0.8), 105_000).unwrap();
    assert_eq!(u4.hits, 4);
    assert!(!u4.prompt, "同簇只提醒一次");
}

#[test]
fn cluster_dedups_hits_within_dedup_window() {
    let mut idx = StrangerIndex::open_in_memory(ccfg(0.5, 3, 30_000)).unwrap();
    let e = one_hot(0);
    assert!(idx.observe(&e, meta(0.8), 0).unwrap().counted);
    let a = idx.observe(&e, meta(0.8), 10_000).unwrap();
    assert!(!a.counted, "10s 内重复不计");
    let b = idx.observe(&e, meta(0.8), 25_000).unwrap();
    assert!(!b.counted);
    assert_eq!(b.hits, 1);
    let c = idx.observe(&e, meta(0.8), 30_000).unwrap();
    assert!(c.counted, "满 30s 计一次");
    assert_eq!(c.hits, 2);
}

#[test]
fn cluster_separates_different_identities_and_merges_close() {
    let mut idx = StrangerIndex::open_in_memory(ccfg(0.5, 3, 0)).unwrap();
    let a = idx.observe(&one_hot(0), meta(0.8), 0).unwrap();
    let close = emb2(1.0, 1.0); // cos 0.707 >= 0.5
    let b = idx.observe(&close, meta(0.8), 1000).unwrap();
    assert_eq!(b.cluster_id, a.cluster_id);
    let far = idx.observe(&one_hot(3), meta(0.8), 2000).unwrap();
    assert_ne!(far.cluster_id, a.cluster_id);
    assert!(far.created);
    assert_eq!(idx.list_clusters().unwrap().len(), 2);
}

#[test]
fn cluster_merges_by_representatives_not_just_centroid() {
    // 阈值 0.80(≈37°)；r1=0°, r2=35°, r3=70°；r3 质量极低使质心偏向 17.5°
    let mut idx = StrangerIndex::open_in_memory(ccfg(0.80, 99, 0)).unwrap();
    let r1 = emb2(1.0, 0.0);
    let r2 = emb2(35f32.to_radians().cos(), 35f32.to_radians().sin());
    let r3 = emb2(70f32.to_radians().cos(), 70f32.to_radians().sin());
    let a = idx.observe(&r1, meta(1.0), 0).unwrap();
    let b = idx.observe(&r2, meta(1.0), 1000).unwrap();
    assert_eq!(b.cluster_id, a.cluster_id);
    let c = idx.observe(&r3, meta(0.001), 2000).unwrap();
    assert_eq!(c.cluster_id, a.cluster_id, "r3 与代表 r2 的 cos=0.819 应归并");
    let centroid = idx.list_clusters().unwrap()[0].centroid.clone();
    let probe = r3.clone();
    assert!(centroid.cosine(&probe) < 0.80, "前提：质心与 probe cos={} 应低于阈值", centroid.cosine(&probe));
    let d = idx.observe(&probe, meta(1.0), 3000).unwrap();
    assert_eq!(d.cluster_id, a.cluster_id, "代表向量命中应归并（不能只看质心）");
    assert_eq!(idx.list_clusters().unwrap().len(), 1);
}

#[test]
fn cluster_name_ignore_block_and_cascade_delete() {
    let mut idx = StrangerIndex::open_in_memory(ccfg(0.5, 2, 0)).unwrap();
    let e = one_hot(3);
    let u = idx.observe(&e, meta(0.8), 0).unwrap();
    idx.name_person(u.person_id, "Alec").unwrap();
    assert_eq!(idx.person_kind(u.person_id).as_deref(), Some("known"));
    let cl = idx.list_clusters().unwrap();
    assert_eq!(cl[0].kind, "known");
    assert_eq!(cl[0].name.as_deref(), Some("Alec"));
    // 命名后不再进入陌生人簇（由模板匹配承接）
    let u2 = idx.observe(&e, meta(0.8), 10).unwrap();
    assert!(u2.created && u2.cluster_id != u.cluster_id);
    // 忽略：仍归并/计数，但不再提醒
    idx.ignore_person(u2.person_id).unwrap();
    assert_eq!(idx.person_kind(u2.person_id).as_deref(), Some("ignored"));
    let mut last = u2.clone();
    for t in [100, 200, 300] {
        last = idx.observe(&e, meta(0.8), t).unwrap();
        assert!(!last.prompt, "ignored 永不提醒");
        assert_eq!(last.cluster_id, u2.cluster_id);
    }
    assert!(last.hits >= 3);
    // 拉黑：仍归并，不提醒
    idx.block_person(u2.person_id).unwrap();
    assert_eq!(idx.person_kind(u2.person_id).as_deref(), Some("blocked"));
    let ub = idx.observe(&e, meta(0.8), 400).unwrap();
    assert_eq!(ub.cluster_id, u2.cluster_id);
    assert!(!ub.prompt);
    // 级联删除
    idx.delete_person(u2.person_id).unwrap();
    assert!(idx.embeddings_of(u2.cluster_id).unwrap().is_empty());
    assert!(idx.list_clusters().unwrap().iter().all(|c| c.person_id != u2.person_id));
}

#[test]
fn cluster_split_moves_embedding_to_new_cluster() {
    let mut idx = StrangerIndex::open_in_memory(ccfg(0.5, 3, 30_000)).unwrap();
    let e0 = one_hot(0);
    let e1 = emb2(0.95, 0.31); // cos(e1,e0)≈0.95
    let u0 = idx.observe(&e0, meta(0.8), 0).unwrap();
    let u1 = idx.observe(&e1, meta(0.8), 1000).unwrap();
    assert_eq!(u0.cluster_id, u1.cluster_id);
    let recs = idx.embeddings_of(u0.cluster_id).unwrap();
    let target = recs.iter().find(|r| r.embedding.cosine(&e1) > 0.99).expect("e1 record");
    let new_c = idx.split(target.id).unwrap();
    assert_ne!(new_c, u0.cluster_id);
    assert_eq!(idx.embeddings_of(u0.cluster_id).unwrap().len(), 1);
    assert_eq!(idx.embeddings_of(new_c).unwrap().len(), 1);
    // 拆分后 e1 去新簇，e0 留原簇
    let a = idx.observe(&e1, meta(0.8), 2000).unwrap();
    assert_eq!(a.cluster_id, new_c);
    let b = idx.observe(&e0, meta(0.8), 3000).unwrap();
    assert_eq!(b.cluster_id, u0.cluster_id);
}

// ---------- P1.5 perf / regression ----------

#[test]
fn config_perf_defaults_and_override() {
    let d = VisionConfig::default();
    assert_eq!(d.perf.intra_threads, 0);
    assert_eq!(d.perf.inter_threads, 0);
    assert!(!d.perf.spin);
    assert!(!d.perf.parallel_execution);
    assert_eq!(d.perf.prepare_threads, 0);
    assert_eq!(d.perf.det_intra_threads, 0);
    assert_eq!(d.perf.rec_intra_threads, 0);
    // 旧配置（无 perf 段）仍能解析并取默认值
    let v = VisionConfig::from_yaml_str("vision:\n  thresholds:\n    high: 0.5\n").unwrap();
    assert_eq!(v.perf.intra_threads, 0);
    assert_eq!(v.thresholds.low, 0.30);
    // 新键可覆盖，其他键保持默认
    let v2 = VisionConfig::from_yaml_str("vision:\n  perf:\n    intra_threads: 4\n    spin: true\n").unwrap();
    assert_eq!(v2.perf.intra_threads, 4);
    assert!(v2.perf.spin);
    assert_eq!(v2.perf.inter_threads, 0);
}

#[test]
fn effective_perf_auto_rule() {
    let p = PerfConfig::default();
    let f = effective_perf(&p, "full");
    let l = effective_perf(&p, "lite");
    assert!(f.intra_threads >= 1 && f.intra_threads <= 16);
    assert!(l.intra_threads >= 1 && l.intra_threads <= 8);
    assert_eq!(l.det_intra_threads, l.intra_threads);
    assert!(l.rec_intra_threads >= 1 && l.rec_intra_threads <= l.intra_threads);
    assert!(l.rec_intra_threads <= 6);
    assert!(f.prepare_threads >= 1 && f.prepare_threads <= 8);
    assert_eq!(f.inter_threads, 1);
    // 显式值不被自动规则覆盖
    let q = PerfConfig { intra_threads: 3, rec_intra_threads: 2, prepare_threads: 5, ..PerfConfig::default() };
    let e = effective_perf(&q, "full");
    assert_eq!((e.intra_threads, e.det_intra_threads, e.rec_intra_threads, e.prepare_threads), (3, 3, 2, 5));
}

#[test]
fn tier_auto_rule_and_override() {
    let cfg = VisionConfig::default();
    assert_eq!(resolve_tier(&cfg, None, 16), "full");
    assert_eq!(resolve_tier(&cfg, None, 8), "full");
    assert_eq!(resolve_tier(&cfg, None, 4), "lite");
    assert_eq!(resolve_tier(&cfg, Some("lite"), 32), "lite");
    assert_eq!(resolve_tier(&cfg, Some("full"), 2), "full");
    assert_eq!(resolve_tier(&cfg, Some("bogus"), 16), "full");
}

#[test]
fn lab_f_lut_accuracy() {
    // LUT+线性插值 vs 原始公式（cbrt / 线性段）
    let mut max_err = 0f32;
    for i in 0..=10500 {
        let t = i as f32 / 10000.0;
        let exact = if t > 0.008856 { t.cbrt() } else { 7.787 * t + 16.0 / 116.0 };
        let got = rw_vision::prepare::lab_f_lut_value(t);
        max_err = max_err.max((exact - got).abs());
    }
    assert!(max_err < 1e-4, "f_lab LUT max_err={max_err}");
}

fn p15_textured_frame(w: u32, h: u32) -> RgbImage {
    let mut img = RgbImage::new(w, h);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let v = ((x * 3 + y * 5) % 97) as u8 + 8;
        *p = Rgb([
            v.saturating_add(((x as f32 * 0.21).sin() * 20.0) as i16 as u8),
            (v / 2).saturating_add(3),
            v.saturating_sub(y as u8 % 11),
        ]);
    }
    img
}

/// P1.5 之前的逐像素标量实现（测试基准参考，勿改语义）
mod legacy_prepare {
    use super::*;
    use image::Rgb;

    #[inline]
    fn srgb_to_linear(c: f32) -> f32 {
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    }
    #[inline]
    fn linear_to_srgb(c: f32) -> f32 {
        if c <= 0.0031308 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
    }
    #[inline]
    fn f_lab(t: f32) -> f32 {
        if t > 0.008856 { t.cbrt() } else { 7.787 * t + 16.0 / 116.0 }
    }
    #[inline]
    fn f_lab_inv(t: f32) -> f32 {
        let t3 = t * t * t;
        if t3 > 0.008856 { t3 } else { (t - 16.0 / 116.0) / 7.787 }
    }
    fn rgb_to_lab(r: u8, g: u8, b: u8, lin: &[f32; 256]) -> (f32, f32, f32) {
        let (rl, gl, bl) = (lin[r as usize], lin[g as usize], lin[b as usize]);
        let x = 0.4124564 * rl + 0.3575761 * gl + 0.1804375 * bl;
        let y = 0.2126729 * rl + 0.7151522 * gl + 0.0721750 * bl;
        let z = 0.0193339 * rl + 0.1191920 * gl + 0.9503041 * bl;
        let fx = f_lab(x / 0.95047);
        let fy = f_lab(y);
        let fz = f_lab(z / 1.08883);
        (116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz))
    }
    fn lab_to_rgb(l: f32, a: f32, b: f32, sl: &[f32; 4097]) -> [u8; 3] {
        let fy = (l + 16.0) / 116.0;
        let fx = fy + a / 500.0;
        let fz = fy - b / 200.0;
        let x = f_lab_inv(fx) * 0.95047;
        let y = f_lab_inv(fy);
        let z = f_lab_inv(fz) * 1.08883;
        let rl = 3.2404542 * x - 1.5371385 * y - 0.4985314 * z;
        let gl = -0.9692660 * x + 1.8760108 * y + 0.0415560 * z;
        let bl = 0.0556434 * x - 0.2040259 * y + 1.0572252 * z;
        let idx = |v: f32| -> usize { ((v.clamp(0.0, 1.0)) * 4096.0).round() as usize };
        [
            sl[idx(rl)].round().clamp(0.0, 255.0) as u8,
            sl[idx(gl)].round().clamp(0.0, 255.0) as u8,
            sl[idx(bl)].round().clamp(0.0, 255.0) as u8,
        ]
    }
    fn gamma_adjust(img: &RgbImage, gamma: f32) -> RgbImage {
        let mut lut = [0u8; 256];
        for i in 0..256 {
            lut[i] = (((i as f32) / 255.0).powf(gamma.max(0.01)) * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        let mut out = img.clone();
        for p in out.pixels_mut() {
            for c in 0..3 {
                p[c] = lut[p[c] as usize];
            }
        }
        out
    }
    fn clahe(img: &RgbImage, clip: f32, tiles: usize) -> RgbImage {
        let (w, h) = (img.width() as usize, img.height() as usize);
        let lin = {
            let mut l = [0f32; 256];
            for i in 0..256 { l[i] = srgb_to_linear(i as f32 / 255.0); }
            l
        };
        let sl = {
            let mut l = [0f32; 4097];
            for i in 0..4097 { l[i] = linear_to_srgb(i as f32 / 4096.0) * 255.0; }
            l
        };
        let n = w * h;
        let mut li = vec![0u8; n];
        let mut av = vec![0f32; n];
        let mut bv = vec![0f32; n];
        let mut hist = vec![0u32; tiles * tiles * 256];
        for y in 0..h {
            for x in 0..w {
                let p = img.get_pixel(x as u32, y as u32);
                let (l, a, b) = rgb_to_lab(p[0], p[1], p[2], &lin);
                let q = ((l / 100.0) * 255.0).round().clamp(0.0, 255.0) as u8;
                let i = y * w + x;
                li[i] = q;
                av[i] = a;
                bv[i] = b;
                let tx = (x * tiles) / w;
                let ty = (y * tiles) / h;
                hist[(ty * tiles + tx) * 256 + q as usize] += 1;
            }
        }
        let avg_tile = (n as f32 / (tiles * tiles) as f32).max(1.0);
        let clip_limit = ((clip.max(0.0) * avg_tile) / 256.0).max(1.0) as u32;
        let mut luts = vec![0u8; tiles * tiles * 256];
        for t in 0..(tiles * tiles) {
            let base = t * 256;
            let mut excess = 0u32;
            let mut total = 0u32;
            for i in 0..256 {
                let c = hist[base + i];
                total += c;
                if c > clip_limit {
                    excess += c - clip_limit;
                    hist[base + i] = clip_limit;
                }
            }
            let inc = excess / 256;
            let rem = excess % 256;
            for i in 0..256 {
                hist[base + i] += inc;
                if (i as u32) < rem { hist[base + i] += 1; }
            }
            let mut cdf = 0u32;
            for i in 0..256 {
                cdf += hist[base + i];
                let v = if total > 0 { (cdf as f32 / total as f32) * 255.0 } else { i as f32 };
                luts[base + i] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
        let mut out = RgbImage::new(img.width(), img.height());
        let tx_max = (tiles - 1) as f32;
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                let q = li[i] as usize;
                let fx = (((x as f32 + 0.5) * tiles as f32) / w as f32 - 0.5).clamp(0.0, tx_max);
                let fy = (((y as f32 + 0.5) * tiles as f32) / h as f32 - 0.5).clamp(0.0, tx_max);
                let x0 = fx.floor() as usize;
                let y0 = fy.floor() as usize;
                let x1 = (x0 + 1).min(tiles - 1);
                let y1 = (y0 + 1).min(tiles - 1);
                let wx = fx - x0 as f32;
                let wy = fy - y0 as f32;
                let g = |tx: usize, ty: usize| -> f32 { luts[(ty * tiles + tx) * 256 + q] as f32 };
                let top = g(x0, y0) * (1.0 - wx) + g(x1, y0) * wx;
                let bot = g(x0, y1) * (1.0 - wx) + g(x1, y1) * wx;
                let val = top * (1.0 - wy) + bot * wy;
                let rgb = lab_to_rgb((val / 255.0) * 100.0, av[i], bv[i], &sl);
                out.put_pixel(x as u32, y as u32, Rgb(rgb));
            }
        }
        out
    }
    const SP: [[f32; 3]; 3] = [[1.0, 2.0, 1.0], [2.0, 4.0, 2.0], [1.0, 2.0, 1.0]];
    fn bilateral3(img: &RgbImage, sigma: f32) -> RgbImage {
        let (w, h) = (img.width() as i32, img.height() as i32);
        let mut rlut = [0f32; 256];
        for d in 0..256 {
            let x = d as f32;
            rlut[d] = (-(x * x) / (2.0 * sigma * sigma)).exp();
        }
        let lum: Vec<u8> = img.pixels().map(|p| rw_vision::prepare::luma_u8(p[0], p[1], p[2]).round() as u8).collect();
        let mut out = img.clone();
        for y in 0..h {
            for x in 0..w {
                let c = lum[(y * w + x) as usize] as i32;
                let mut acc = [0f32; 3];
                let mut wsum = 0f32;
                for dy in -1..=1i32 {
                    for dx in -1..=1i32 {
                        let nx = (x + dx).clamp(0, w - 1);
                        let ny = (y + dy).clamp(0, h - 1);
                        let d = ((lum[(ny * w + nx) as usize] as i32) - c).unsigned_abs() as usize;
                        let wt = SP[(dy + 1) as usize][(dx + 1) as usize] * rlut[d.min(255)];
                        let px = img.get_pixel(nx as u32, ny as u32);
                        for k in 0..3 { acc[k] += px[k] as f32 * wt; }
                        wsum += wt;
                    }
                }
                let p = out.get_pixel_mut(x as u32, y as u32);
                if wsum > 0.0 {
                    for k in 0..3 { p[k] = (acc[k] / wsum).round().clamp(0.0, 255.0) as u8; }
                }
            }
        }
        out
    }
    fn unsharp(img: &RgbImage, amount: f32) -> RgbImage {
        let (w, h) = (img.width() as i32, img.height() as i32);
        let mut out = img.clone();
        for y in 0..h {
            for x in 0..w {
                let mut acc = [0f32; 3];
                for dy in -1..=1i32 {
                    for dx in -1..=1i32 {
                        let nx = (x + dx).clamp(0, w - 1);
                        let ny = (y + dy).clamp(0, h - 1);
                        let px = img.get_pixel(nx as u32, ny as u32);
                        for k in 0..3 { acc[k] += px[k] as f32; }
                    }
                }
                let p = out.get_pixel_mut(x as u32, y as u32);
                for k in 0..3 {
                    let blur = acc[k] / 9.0;
                    p[k] = (p[k] as f32 + amount * (p[k] as f32 - blur)).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        out
    }
    pub fn enhance(img: &RgbImage, cfg: &LowLightConfig) -> RgbImage {
        if !cfg.enabled || img.is_empty() {
            return img.clone();
        }
        let mut out = img.clone();
        let l0 = mean_luma(&out);
        if l0 > 1e-4 && l0 < cfg.target_luma {
            let gain = (cfg.target_luma / l0).min(cfg.max_gain);
            if gain > 1.0001 {
                for p in out.pixels_mut() {
                    for c in 0..3 {
                        p[c] = ((p[c] as f32) * gain).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
            let l1 = mean_luma(&out);
            if l1 > 1e-4 && l1 < cfg.target_luma {
                let gamma = (l1 / cfg.target_luma).clamp(0.45, 1.0);
                if gamma < 0.999 {
                    out = gamma_adjust(&out, gamma);
                }
            }
        }
        out = clahe(&out, cfg.clahe_clip, 8);
        if cfg.denoise {
            out = bilateral3(&out, 12.0);
        }
        if cfg.sharpen {
            out = unsharp(&out, 0.6);
        }
        out
    }
}

#[test]
fn prepare_matches_legacy_reference() {
    let img = p15_textured_frame(96, 64);
    for cfg in [
        LowLightConfig::default(),
        LowLightConfig { sharpen: true, ..LowLightConfig::default() },
        LowLightConfig { denoise: false, ..LowLightConfig::default() },
    ] {
        let new_out = enhance_low_light(&img, &cfg);
        let old_out = legacy_prepare::enhance(&img, &cfg);
        assert_eq!(new_out.as_raw().len(), old_out.as_raw().len());
        let mut max_diff = 0i32;
        let mut diff_cnt = 0usize;
        for (a, b) in new_out.as_raw().iter().zip(old_out.as_raw().iter()) {
            let d = (*a as i32 - *b as i32).abs();
            max_diff = max_diff.max(d);
            if d > 0 { diff_cnt += 1; }
        }
        let total = new_out.as_raw().len();
        assert!(max_diff <= 1, "max_diff={max_diff} diff={diff_cnt}/{total} cfg={cfg:?}");
        assert!(diff_cnt * 10 <= total, "diff={diff_cnt}/{total} cfg={cfg:?}");
    }
}

#[test]
fn prepare_parallel_is_deterministic() {
    let img = p15_textured_frame(160, 120);
    let cfg = LowLightConfig::default();
    let a = enhance_low_light(&img, &cfg);
    let b = enhance_low_light(&img, &cfg);
    assert_eq!(a.as_raw(), b.as_raw());
}
