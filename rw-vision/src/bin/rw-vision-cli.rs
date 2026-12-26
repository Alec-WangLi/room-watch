//! rw-vision-cli：bench / eval / calibrate / cluster-eval / enroll / whoami
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use image::{Rgb, RgbImage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use rw_vision::*;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

struct Args {
    cmd: String,
    opts: HashMap<String, String>,
}

fn parse_args() -> Args {
    let mut cmd = String::new();
    let mut opts = HashMap::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == "--help" || a == "-h" {
            cmd = "help".into();
            break;
        }
        if let Some(rest) = a.strip_prefix("--") {
            if let Some((k, v)) = rest.split_once('=') {
                opts.insert(k.to_string(), v.to_string());
            } else {
                let v = it.next().unwrap_or_else(|| "true".into());
                opts.insert(rest.to_string(), v);
            }
        } else if cmd.is_empty() {
            cmd = a;
        }
    }
    Args { cmd, opts }
}

fn print_help() {
    println!(
        "rw-vision-cli <command> [--key value]\n  bench        [--img PATH] [--runs N] [--tier full|lite] [--out FILE]\n               [--det MODEL] [--rec MODEL] [--intra-threads N] [--det-intra N] [--rec-intra N] [--inter-threads N]\n               [--spin true|false] [--parallel-execution true|false] [--prepare-threads N]\n  eval         [--dataset DIR] [--out FILE]\n  calibrate    [--dataset DIR] [--out FILE]\n  cluster-eval [--dataset DIR] [--out FILE]\n  enroll       --name NAME --img FILE [--kind owner|known] [--store FILE]\n  whoami       --img FILE [--store FILE] [--db FILE]\n  common: [--config config.yaml] [--models-dir DIR] [--tier full|lite]\n  env: ORT_DYLIB_PATH (onnxruntime.dll), RW_MODELS_DIR"
    );
}

fn exe_ancestor_candidates(rel: &str) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(|p| p.to_path_buf());
        for _ in 0..5 {
            if let Some(d) = &dir {
                v.push(d.join(rel));
                dir = d.parent().map(|p| p.to_path_buf());
            } else {
                break;
            }
        }
    }
    v
}

fn resolve_config(args: &Args) -> Result<VisionConfig, String> {
    if let Some(p) = args.opts.get("config") {
        return VisionConfig::from_file(Path::new(p));
    }
    let mut cands = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        cands.push(cwd.join("rw-vision").join("config.yaml"));
        cands.push(cwd.join("config.yaml"));
    }
    cands.extend(exe_ancestor_candidates("rw-vision/config.yaml"));
    cands.extend(exe_ancestor_candidates("config.yaml"));
    if let Some(p) = cands.into_iter().find(|p| p.exists()) {
        return VisionConfig::from_file(&p);
    }
    Ok(VisionConfig::default())
}

fn resolve_models_dir(args: &Args) -> Result<PathBuf, String> {
    if let Some(p) = args.opts.get("models-dir") {
        return Ok(PathBuf::from(p));
    }
    if let Ok(p) = std::env::var("RW_MODELS_DIR") {
        if !p.trim().is_empty() {
            return Ok(PathBuf::from(p.trim()));
        }
    }
    let mut cands = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        cands.push(cwd.join("models"));
        cands.push(cwd.join("rw").join("models"));
    }
    cands.extend(exe_ancestor_candidates("models"));
    cands.extend(exe_ancestor_candidates("rw/models"));
    if let Some(p) = cands.iter().find(|p| p.exists()) {
        return Ok(p.clone());
    }
    Err(format!(
        "models dir not found; tried: {}",
        cands.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
    ))
}

fn open_vision(args: &Args, cfg: &VisionConfig) -> Result<OnnxVision, String> {
    let md = resolve_models_dir(args)?;
    let tier = args.opts.get("tier").map(|s| s.as_str());
    OnnxVision::load(cfg, &md, tier)
}

fn parse_bool_opt(v: &str) -> Result<bool, String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!("invalid bool value: {other}")),
    }
}

/// bench 专用：CLI 性能覆盖仅作用于本进程配置副本，不改配置文件
fn apply_perf_overrides(cfg: &mut VisionConfig, args: &Args) -> Result<(), String> {
    if let Some(v) = args.opts.get("intra-threads") {
        cfg.perf.intra_threads = v.trim().parse().map_err(|_| format!("invalid --intra-threads: {v}"))?;
    }
    if let Some(v) = args.opts.get("inter-threads") {
        cfg.perf.inter_threads = v.trim().parse().map_err(|_| format!("invalid --inter-threads: {v}"))?;
    }
    if let Some(v) = args.opts.get("det-intra") {
        cfg.perf.det_intra_threads = v.trim().parse().map_err(|_| format!("invalid --det-intra: {v}"))?;
    }
    if let Some(v) = args.opts.get("rec-intra") {
        cfg.perf.rec_intra_threads = v.trim().parse().map_err(|_| format!("invalid --rec-intra: {v}"))?;
    }
    if let Some(v) = args.opts.get("spin") {
        cfg.perf.spin = parse_bool_opt(v)?;
    }
    if let Some(v) = args.opts.get("parallel-execution") {
        cfg.perf.parallel_execution = parse_bool_opt(v)?;
    }
    if let Some(v) = args.opts.get("prepare-threads") {
        cfg.perf.prepare_threads = v.trim().parse().map_err(|_| format!("invalid --prepare-threads: {v}"))?;
    }
    Ok(())
}

fn open_vision_with(args: &Args, cfg: &VisionConfig, det: Option<&str>, rec: Option<&str>) -> Result<OnnxVision, String> {
    let md = resolve_models_dir(args)?;
    let tier = args.opts.get("tier").map(|s| s.as_str());
    match (det, rec) {
        (None, None) => OnnxVision::load(cfg, &md, tier),
        _ => OnnxVision::load_with_models(cfg, &md, tier, det, rec),
    }
}

fn write_json(path: &str, v: &Value) -> Result<(), String> {
    if let Some(p) = Path::new(path).parent() {
        if !p.as_os_str().is_empty() {
            fs::create_dir_all(p).map_err(e2s)?;
        }
    }
    fs::write(path, serde_json::to_string_pretty(v).map_err(e2s)?).map_err(e2s)
}

#[derive(Serialize, Deserialize)]
struct TemplateFile {
    templates: Vec<TemplateJson>,
}

#[derive(Serialize, Deserialize)]
struct TemplateJson {
    name: String,
    kind: String,
    variant: String,
    emb: Vec<f32>,
}

fn load_store(path: &Path) -> Result<TemplateStore, String> {
    if !path.exists() {
        return Ok(TemplateStore::new());
    }
    let s = fs::read_to_string(path).map_err(e2s)?;
    let f: TemplateFile = serde_json::from_str(&s).map_err(e2s)?;
    let mut store = TemplateStore::new();
    for t in f.templates {
        let mut v = [0f32; EMBED_DIM];
        let n = t.emb.len().min(EMBED_DIM);
        v[..n].copy_from_slice(&t.emb[..n]);
        let kind = PersonKind::from_str(&t.kind).ok_or_else(|| format!("bad kind in store: {}", t.kind))?;
        store.add(&t.name, kind, Embedding(v), &t.variant);
    }
    Ok(store)
}

fn save_store(path: &Path, store: &TemplateStore) -> Result<(), String> {
    if let Some(p) = path.parent() {
        if !p.as_os_str().is_empty() {
            fs::create_dir_all(p).map_err(e2s)?;
        }
    }
    let f = TemplateFile {
        templates: store
            .templates
            .iter()
            .map(|t| TemplateJson {
                name: t.name.clone(),
                kind: t.kind.as_str().to_string(),
                variant: t.variant.clone(),
                emb: t.emb.0.to_vec(),
            })
            .collect(),
    };
    fs::write(path, serde_json::to_string_pretty(&f).map_err(e2s)?).map_err(e2s)
}

fn best_over(store: &TemplateStore, a: &FaceAnalysis) -> Option<(String, PersonKind, f32)> {
    let mut best = store.best_match(&a.embedding);
    if let Some(alt) = &a.alt_embedding {
        if let Some(b2) = store.best_match(alt) {
            if best.as_ref().map(|b| b2.2 > b.2).unwrap_or(true) {
                best = Some(b2);
            }
        }
    }
    best
}

fn quality_json(q: &QualityReport) -> Value {
    json!({
        "passed": q.passed,
        "det_score": q.det_score,
        "face_side_px": q.face_side_px,
        "blur": q.blur,
        "luma_mean": q.luma_mean,
        "yaw": q.yaw,
        "pitch": q.pitch,
        "landmarks_ok": q.landmarks_ok,
        "reasons": q.reasons
    })
}

fn decision_str(d: Decision) -> &'static str {
    match d {
        Decision::Match => "match",
        Decision::Uncertain => "uncertain",
        Decision::Stranger => "stranger",
    }
}

fn synthetic_frame(w: u32, h: u32) -> RgbImage {
    let mut img = RgbImage::new(w, h);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let fx = x as f32 / w as f32;
        let fy = y as f32 / h as f32;
        let v = (0.12 + 0.04 * ((fx * 37.0).sin() * (fy * 29.0).cos()) + 0.03 * ((x as f32) * 0.7).sin()).clamp(0.0, 1.0);
        let b = (v * 255.0) as u8;
        *p = Rgb([b, b.saturating_add(2), b.saturating_add(4)]);
    }
    img
}

fn median(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

fn cmd_bench(args: &Args) -> Result<(), String> {
    let mut cfg = resolve_config(args)?;
    apply_perf_overrides(&mut cfg, args)?;
    let det_override = args.opts.get("det").map(|s| s.as_str());
    let rec_override = args.opts.get("rec").map(|s| s.as_str());
    let mut vision = open_vision_with(args, &cfg, det_override, rec_override)?;
    let runs: usize = args.opts.get("runs").and_then(|s| s.parse().ok()).unwrap_or(10).max(1);
    let custom_img = args.opts.get("img").cloned();
    let frame: RgbImage = match &custom_img {
        Some(p) => image::open(p).map_err(|e| format!("open {p}: {e}"))?.to_rgb8(),
        None => synthetic_frame(640, 480),
    };
    for _ in 0..2 {
        let _ = vision.analyze_roi(&frame, &cfg)?;
    }
    let (mut prep, mut det, mut align_t, mut emb_t, mut total) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut faces = 0usize;
    for _ in 0..runs {
        let t_all = Instant::now();
        let t = Instant::now();
        let enhanced = enhance_low_light(&frame, &cfg.low_light);
        prep.push(t.elapsed().as_secs_f64() * 1000.0);
        let t = Instant::now();
        let hits = vision.detector.detect(&enhanced)?;
        det.push(t.elapsed().as_secs_f64() * 1000.0);
        faces = hits.len();
        if let Some(h) = hits.first() {
            let t = Instant::now();
            let aligned = align_face(&enhanced, &h.landmarks);
            align_t.push(t.elapsed().as_secs_f64() * 1000.0);
            let t = Instant::now();
            if let Some(a) = aligned {
                let _ = vision.embedder.embed(&a)?;
            }
            emb_t.push(t.elapsed().as_secs_f64() * 1000.0);
        } else {
            let t = Instant::now();
            let a = AlignedFace::solid(112, 112, [128, 128, 128]);
            align_t.push(t.elapsed().as_secs_f64() * 1000.0);
            let t = Instant::now();
            let _ = vision.embedder.embed(&a)?;
            emb_t.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        total.push(t_all.elapsed().as_secs_f64() * 1000.0);
    }
    let mean_total = total.iter().sum::<f64>() / total.len() as f64;
    let eff = effective_perf(&cfg.perf, &vision.tier);
    let rep = json!({
        "tier": vision.tier,
        "det_model": &vision.det_model,
        "rec_model": &vision.rec_model,
        "perf": {
            "intra_threads": eff.intra_threads,
            "det_intra_threads": eff.det_intra_threads,
            "rec_intra_threads": eff.rec_intra_threads,
            "inter_threads": eff.inter_threads,
            "spin": eff.spin,
            "parallel_execution": eff.parallel_execution,
            "prepare_threads": eff.prepare_threads,
            "auto_threads_rule": "full=min(cores,16); lite=det min(cores,8)/rec min(cores,6); prepare=min(cores,8)"
        },
        "frame": [frame.width(), frame.height()],
        "synth_frame": custom_img.is_none(),
        "runs": runs,
        "faces_detected": faces,
        "synthetic_embed_when_no_face": faces == 0,
        "median_ms": {
            "prepare": median(&mut prep),
            "detect": median(&mut det),
            "align": median(&mut align_t),
            "embed": median(&mut emb_t),
            "total": median(&mut total),
        },
        "mean_ms": { "total": mean_total }
    });
    if let Some(out) = args.opts.get("out") {
        write_json(out, &rep)?;
    }
    println!("{}", serde_json::to_string_pretty(&rep).map_err(e2s)?);
    Ok(())
}

#[derive(Clone)]
struct Sample {
    path: String,
    split: String,
    identity: String,
    emb: Embedding,
}

fn is_image(p: &Path) -> bool {
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp" | "webp")
}

fn collect_dataset(dir: &Path, vision: &mut OnnxVision, cfg: &VisionConfig) -> Result<(Vec<Sample>, usize), String> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for split in ["owner", "stranger"] {
        let sdir = dir.join(split);
        if !sdir.is_dir() {
            continue;
        }
        let mut dirs = vec![sdir.clone()];
        if let Ok(rd) = fs::read_dir(&sdir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    dirs.push(p);
                }
            }
        }
        for sd in dirs {
            if let Ok(rd) = fs::read_dir(&sd) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.is_file() && is_image(&p) {
                        files.push((split.to_string(), p));
                    }
                }
            }
        }
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));
    let mut samples = Vec::new();
    let mut skipped = 0usize;
    for (split, p) in files {
        match vision.analyze_image(&p, cfg) {
            Ok(out) => match out.analysis {
                Some(a) => {
                    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
                    let identity = identity_of(&split, &stem);
                    samples.push(Sample { path: p.display().to_string(), split, identity, emb: a.embedding });
                }
                None => skipped += 1,
            },
            Err(e) => {
                eprintln!("skip {}: {e}", p.display());
                skipped += 1;
            }
        }
    }
    Ok((samples, skipped))
}

/// owner_* 全部视为同一人（正样本）；其它按去掉末尾 `_<数字>` 归一
fn identity_of(split: &str, stem: &str) -> String {
    if split == "owner" || stem.starts_with("owner_") {
        return "owner".to_string();
    }
    let parts: Vec<&str> = stem.split('_').collect();
    if parts.len() > 1 && parts.last().map(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())).unwrap_or(false) {
        parts[..parts.len() - 1].join("_")
    } else {
        stem.to_string()
    }
}

fn dataset_pairs(samples: &[Sample]) -> Result<(Vec<f32>, Vec<f32>, usize, usize), String> {
    let owners: Vec<&Sample> = samples.iter().filter(|s| s.split == "owner").collect();
    let strangers: Vec<&Sample> = samples.iter().filter(|s| s.split == "stranger").collect();
    if owners.len() < 2 || strangers.is_empty() {
        return Err(format!("insufficient images: owner={} stranger={}", owners.len(), strangers.len()));
    }
    let mut pos = Vec::new();
    for i in 0..owners.len() {
        for j in i + 1..owners.len() {
            pos.push(owners[i].emb.cosine(&owners[j].emb));
        }
    }
    let mut neg = Vec::new();
    for o in &owners {
        for s in &strangers {
            neg.push(o.emb.cosine(&s.emb));
        }
    }
    for i in 0..strangers.len() {
        for j in i + 1..strangers.len() {
            if strangers[i].identity != strangers[j].identity {
                neg.push(strangers[i].emb.cosine(&strangers[j].emb));
            }
        }
    }
    Ok((pos, neg, owners.len(), strangers.len()))
}

fn rates(pos: &[f32], neg: &[f32], t: f32) -> (f32, f32) {
    let far = if neg.is_empty() {
        0.0
    } else {
        neg.iter().filter(|s| **s >= t).count() as f32 / neg.len() as f32
    };
    let frr = if pos.is_empty() {
        0.0
    } else {
        pos.iter().filter(|s| **s < t).count() as f32 / pos.len() as f32
    };
    (far, frr)
}

fn eer_scan(pos: &[f32], neg: &[f32]) -> (f32, f32, f32) {
    let (mut best_t, mut best_gap, mut best_far, mut best_frr) = (0.5f32, f32::MAX, 1.0f32, 1.0f32);
    for i in 0..=100 {
        let t = i as f32 * 0.01;
        let (far, frr) = rates(pos, neg, t);
        let gap = (far - frr).abs();
        if gap < best_gap {
            best_gap = gap;
            best_t = t;
            best_far = far;
            best_frr = frr;
        }
    }
    (best_t, (best_far + best_frr) / 2.0, best_far)
}

fn far1_scan(pos: &[f32], neg: &[f32]) -> (f32, f32, f32) {
    for i in 0..=100 {
        let t = i as f32 * 0.01;
        let (far, frr) = rates(pos, neg, t);
        if far <= 0.01 {
            return (t, far, frr);
        }
    }
    (0.99, 0.0, 1.0)
}

fn threshold_table(pos: &[f32], neg: &[f32]) -> Vec<Value> {
    let mut rows = Vec::new();
    for i in 1..=18 {
        let t = i as f32 * 0.05;
        let (far, frr) = rates(pos, neg, t);
        rows.push(json!({"threshold": (t * 100.0).round() / 100.0, "far": far, "frr": frr}));
    }
    rows
}

fn write_blocked_report(path: &str, dataset: &str, reason: &str, extra: Value) -> Result<(), String> {
    let mut rep = json!({
        "status": "BLOCKED",
        "reason": reason,
        "dataset": dataset,
        "calibrated_on_real_lowlight": false,
        "notes": "未在真实暗光集上校准；无数据集不造数。"
    });
    if let (Some(obj), Some(extra_obj)) = (rep.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            obj.insert(k.clone(), v.clone());
        }
    }
    write_json(path, &rep)?;
    println!("BLOCKED: {reason}");
    eprintln!("report -> {path}");
    Ok(())
}

fn cmd_eval(args: &Args) -> Result<(), String> {
    let out_path = args.opts.get("out").cloned().unwrap_or_else(|| "P1-eval-report.json".into());
    let dataset = args.opts.get("dataset").cloned().unwrap_or_else(|| "work/datasets/face_eval".into());
    let ds = PathBuf::from(&dataset);
    let extra = json!({"new_chain": null, "legacy_chain": null, "thresholds_default": {"high": 0.42, "low": 0.30}});
    if !ds.is_dir() {
        return write_blocked_report(&out_path, &dataset, &format!("dataset dir not found: {}", ds.display()), extra);
    }
    let cfg = resolve_config(args)?;
    let mut vision = open_vision(args, &cfg)?;
    let (samples, skipped) = collect_dataset(&ds, &mut vision, &cfg)?;
    let (pos, neg, n_owners, n_strangers) = match dataset_pairs(&samples) {
        Ok(v) => v,
        Err(e) => return write_blocked_report(&out_path, &dataset, &format!("{e}; skipped_or_rejected={skipped}"), extra),
    };
    let (t_eer, eer, _) = eer_scan(&pos, &neg);
    let (t_far1, far1, frr_at_far1) = far1_scan(&pos, &neg);
    let rep = json!({
        "status": "ok",
        "dataset": dataset,
        "calibrated_on_real_lowlight": false,
        "notes": "评测集由用户后续提供；仅当包含真实暗光样本时才能宣称已校准。旧链(YuNet+SFace)数值需同数据集另行跑旧链，本报告 legacy_chain=null，不做推测。",
        "tier": vision.tier,
        "images_used": samples.len(),
        "images_skipped_or_rejected": skipped,
        "owner_images": n_owners,
        "stranger_images": n_strangers,
        "new_chain": {
            "pos_pairs": pos.len(),
            "neg_pairs": neg.len(),
            "eer": eer,
            "eer_threshold": t_eer,
            "far_at_far1_threshold": far1,
            "frr_at_far1_threshold": frr_at_far1,
            "far1_threshold": t_far1,
            "threshold_table": threshold_table(&pos, &neg)
        },
        "legacy_chain": null
    });
    write_json(&out_path, &rep)?;
    println!("eval status=ok pos_pairs={} neg_pairs={} eer={:.4} eer_threshold={:.2} far@1%={:.4} frr@far1={:.4}", pos.len(), neg.len(), eer, t_eer, far1, frr_at_far1);
    eprintln!("report -> {out_path}");
    Ok(())
}

fn cmd_calibrate(args: &Args) -> Result<(), String> {
    let dataset = args.opts.get("dataset").cloned().unwrap_or_else(|| "work/datasets/face_eval".into());
    let ds = PathBuf::from(&dataset);
    if !ds.is_dir() {
        println!("BLOCKED: dataset dir not found: {}", ds.display());
        return Ok(());
    }
    let cfg = resolve_config(args)?;
    let mut vision = open_vision(args, &cfg)?;
    let (samples, skipped) = collect_dataset(&ds, &mut vision, &cfg)?;
    let (pos, neg, n_owners, n_strangers) = dataset_pairs(&samples)?;
    let (t_eer, eer, far_eer) = eer_scan(&pos, &neg);
    let (t_far1, far1, frr_far1) = far1_scan(&pos, &neg);
    let rep = json!({
        "status": "ok",
        "dataset": dataset,
        "calibrated_on_real_lowlight": false,
        "owner_images": n_owners,
        "stranger_images": n_strangers,
        "skipped_or_rejected": skipped,
        "pos_pairs": pos.len(),
        "neg_pairs": neg.len(),
        "eer": eer,
        "eer_threshold": t_eer,
        "far_at_eer": far_eer,
        "far1_threshold": t_far1,
        "far_at_far1": far1,
        "frr_at_far1": frr_far1,
        "threshold_table": threshold_table(&pos, &neg)
    });
    if let Some(out) = args.opts.get("out") {
        write_json(out, &rep)?;
    }
    println!("{}", serde_json::to_string_pretty(&rep).map_err(e2s)?);
    Ok(())
}

fn cmd_cluster_eval(args: &Args) -> Result<(), String> {
    let out_path = args
        .opts
        .get("out")
        .cloned()
        .unwrap_or_else(|| "work/notes/P1-cluster-eval-report.json".into());
    let dataset = args.opts.get("dataset").cloned().unwrap_or_else(|| "work/datasets/face_eval".into());
    let ds = PathBuf::from(&dataset);
    let extra = json!({"merge_recall": null, "false_merge_rate": null});
    if !ds.is_dir() {
        return write_blocked_report(&out_path, &dataset, &format!("dataset dir not found: {}", ds.display()), extra);
    }
    let cfg = resolve_config(args)?;
    let mut vision = open_vision(args, &cfg)?;
    let (samples, skipped) = collect_dataset(&ds, &mut vision, &cfg)?;
    let strangers: Vec<&Sample> = samples.iter().filter(|s| s.split == "stranger").collect();
    if strangers.len() < 2 {
        let reason = format!(
            "insufficient stranger images: {} (skipped_or_rejected={}); owner/* 仅作模板，不参与陌生人聚类评估",
            strangers.len(),
            skipped
        );
        return write_blocked_report(&out_path, &dataset, &reason, extra);
    }
    let ccfg = ClusterConfig {
        cluster_threshold: cfg.thresholds.cluster,
        prompt_after_hits: cfg.stranger.prompt_after_hits,
        hit_dedup_ms: 0,
    };
    let mut idx = StrangerIndex::open_in_memory(ccfg)?;
    let mut assigned: Vec<(String, i64)> = Vec::new();
    for (i, s) in strangers.iter().enumerate() {
        let u = idx.observe(
            &s.emb,
            ObserveMeta { quality: 0.8, source: format!("dataset:{}", s.path), face_path: Some(s.path.clone()) },
            i as i64 * 1000,
        )?;
        assigned.push((s.identity.clone(), u.cluster_id));
    }
    let (mut same_total, mut same_merged, mut diff_total, mut diff_merged) = (0u32, 0u32, 0u32, 0u32);
    for i in 0..assigned.len() {
        for j in i + 1..assigned.len() {
            if assigned[i].0 == assigned[j].0 {
                same_total += 1;
                if assigned[i].1 == assigned[j].1 {
                    same_merged += 1;
                }
            } else {
                diff_total += 1;
                if assigned[i].1 == assigned[j].1 {
                    diff_merged += 1;
                }
            }
        }
    }
    let merge_recall = if same_total == 0 { 0.0 } else { same_merged as f64 / same_total as f64 };
    let false_merge_rate = if diff_total == 0 { 0.0 } else { diff_merged as f64 / diff_total as f64 };
    let identities: std::collections::BTreeSet<&str> = strangers.iter().map(|s| s.identity.as_str()).collect();
    let reps = json!({
        "status": "ok",
        "dataset": dataset,
        "calibrated_on_real_lowlight": false,
        "thresholds": {"cluster": cfg.thresholds.cluster},
        "stranger_images": strangers.len(),
        "skipped_or_rejected": skipped,
        "identities": identities.len(),
        "clusters_formed": idx.list_clusters()?.len(),
        "same_identity_pairs": same_total,
        "different_identity_pairs": diff_total,
        "merge_recall": merge_recall,
        "false_merge_rate": false_merge_rate,
        "notes": "身份键 = 文件名去掉末尾 _<数字>；仅统计 stranger/* 图像。目标是归并召回>=0.80、错并率<=0.02（需真实数据校准阈值）。"
    });
    write_json(&out_path, &reps)?;
    println!(
        "cluster-eval status=ok stranger_images={} identities={} merge_recall={:.4} false_merge_rate={:.4}",
        strangers.len(),
        identities.len(),
        merge_recall,
        false_merge_rate
    );
    eprintln!("report -> {out_path}");
    Ok(())
}

fn cmd_enroll(args: &Args) -> Result<(), String> {
    let name = args.opts.get("name").cloned().ok_or("--name required")?;
    let img = args.opts.get("img").cloned().ok_or("--img required")?;
    let kind = match args.opts.get("kind").map(|s| s.as_str()).unwrap_or("known") {
        "owner" => PersonKind::Owner,
        "known" => PersonKind::Known,
        other => return Err(format!("bad --kind {other}")),
    };
    let store_path = PathBuf::from(args.opts.get("store").cloned().unwrap_or_else(|| "rw-vision-data/templates.json".into()));
    let cfg = resolve_config(args)?;
    let mut vision = open_vision(args, &cfg)?;
    let out = vision.analyze_image(Path::new(&img), &cfg)?;
    let a = out
        .analysis
        .ok_or_else(|| format!("no usable face in {img} (quality rejects: {})", out.rejects.len()))?;
    let mut store = load_store(&store_path)?;
    store.templates.retain(|t| t.name != name);
    store.add(&name, kind, a.embedding.clone(), "base");
    if let Some(alt) = &a.alt_embedding {
        store.add(&name, kind, alt.clone(), "original_light");
    }
    for g in [0.55f32, 0.75f32] {
        let variant = a.aligned.gamma(g);
        let e = vision.embedder.embed(&variant)?;
        store.add(&name, kind, e, &format!("gamma_{g:.2}"));
    }
    save_store(&store_path, &store)?;
    let added = store.templates.iter().filter(|t| t.name == name).count();
    println!(
        "enroll status=ok name={} kind={} templates={} store={}",
        name,
        kind.as_str(),
        added,
        store_path.display()
    );
    Ok(())
}

fn cmd_whoami(args: &Args) -> Result<(), String> {
    let img = args.opts.get("img").cloned().ok_or("--img required")?;
    let store_path = PathBuf::from(args.opts.get("store").cloned().unwrap_or_else(|| "rw-vision-data/templates.json".into()));
    let db_path = PathBuf::from(args.opts.get("db").cloned().unwrap_or_else(|| "rw-vision-data/vision.db".into()));
    let cfg = resolve_config(args)?;
    let mut vision = open_vision(args, &cfg)?;
    let store = load_store(&store_path)?;
    let out = vision.analyze_image(Path::new(&img), &cfg)?;
    let Some(a) = out.analysis else {
        let rep = json!({
            "image": img,
            "found": false,
            "decision": "reject",
            "rejects": out.rejects.iter().map(quality_json).collect::<Vec<_>>()
        });
        println!("{}", serde_json::to_string_pretty(&rep).map_err(e2s)?);
        return Ok(());
    };
    let best = best_over(&store, &a);
    let sim = best.as_ref().map(|b| b.2).unwrap_or(-1.0);
    let dec = decide(sim, cfg.thresholds.high, cfg.thresholds.low);
    let mut rep = json!({
        "image": img,
        "found": true,
        "tier": vision.tier,
        "bbox": a.hit.bbox,
        "det_score": a.hit.det_score,
        "quality": quality_json(&a.quality),
        "similarity": if best.is_some() { sim } else { 0.0 },
        "decision": decision_str(dec)
    });
    if dec == Decision::Match {
        if let Some((name, kind, s)) = best {
            rep["matched"] = json!({"name": name, "kind": kind.as_str(), "similarity": s});
        }
    }
    if dec == Decision::Stranger {
        let mut idx = StrangerIndex::open(
            &db_path,
            ClusterConfig {
                cluster_threshold: cfg.thresholds.cluster,
                prompt_after_hits: cfg.stranger.prompt_after_hits,
                hit_dedup_ms: (cfg.stranger.hit_dedup_seconds as i64) * 1000,
            },
        )?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let u = idx.observe(
            &a.embedding,
            ObserveMeta { quality: 0.8, source: "cli:whoami".into(), face_path: Some(img.clone()) },
            now_ms,
        )?;
        rep["cluster"] = json!({
            "cluster_id": u.cluster_id,
            "person_id": u.person_id,
            "created": u.created,
            "counted": u.counted,
            "hits": u.hits,
            "prompt": u.prompt
        });
    }
    println!("{}", serde_json::to_string_pretty(&rep).map_err(e2s)?);
    Ok(())
}

fn main() {
    let args = parse_args();
    let res = match args.cmd.as_str() {
        "bench" => cmd_bench(&args),
        "eval" => cmd_eval(&args),
        "calibrate" => cmd_calibrate(&args),
        "cluster-eval" => cmd_cluster_eval(&args),
        "enroll" => cmd_enroll(&args),
        "whoami" => cmd_whoami(&args),
        "help" | "" => {
            print_help();
            Ok(())
        }
        other => Err(format!("unknown subcommand: {other} (try --help)")),
    };
    if let Err(e) = res {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
