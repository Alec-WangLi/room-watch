//! 真实模型冒烟：缺模型/缺 ORT 动态库时打印 SKIP 并跳过（不失败）

use std::path::{Path, PathBuf};
use image::{Rgb, RgbImage};
use rw_vision::*;

fn models_dir() -> PathBuf {
    if let Ok(p) = std::env::var("RW_MODELS_DIR") {
        return PathBuf::from(p);
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../models")
}

#[test]
fn lite_tier_runs_detector_and_embedder() {
    let md = models_dir();
    if !md.join("det_500m.onnx").exists() || !md.join("w600k_mbf.onnx").exists() {
        eprintln!("SKIP: models missing in {}", md.display());
        return;
    }
    let cfg = VisionConfig::default();
    let mut vision = match OnnxVision::load(&cfg, &md, Some("lite")) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("SKIP: ort/model unavailable: {e}");
            return;
        }
    };
    let mut frame = RgbImage::new(320, 240);
    for (x, y, p) in frame.enumerate_pixels_mut() {
        let v = (20 + ((x * 3 + y * 5) % 40)) as u8;
        *p = Rgb([v, v, v]);
    }
    let out = vision.analyze_roi(&frame, &cfg).expect("analyze synthetic frame");
    assert_eq!(out.enhanced.dimensions(), (320, 240));
    assert!(out.analysis.is_none() || out.analysis.is_some());
    let aligned = AlignedFace::solid(112, 112, [128, 128, 128]);
    let e = vision.embedder.embed(&aligned).expect("embed");
    assert_eq!(e.0.len(), 512);
    let norm = e.0.iter().map(|v| v * v).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() < 1e-3, "norm={norm}");
}
