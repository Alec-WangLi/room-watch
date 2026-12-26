//! 质量门控：det_score / 人脸短边 / 模糊 / 亮度 / 姿态（关键点估算）/ 关键点完整性
use image::{GrayImage, RgbImage};
use crate::config::QualityConfig;
use crate::prepare::luma_u8;

#[derive(Debug, Clone)]
pub struct FaceHit {
    /// 原图像素坐标 [x1,y1,x2,y2]
    pub bbox: [f32; 4],
    pub det_score: f32,
    /// 5 个关键点，必须使用原图坐标系（旧链 F.9 坑：不得用 crop 偏移错位）
    pub landmarks: [[f32; 2]; 5],
}

#[derive(Debug, Clone)]
pub struct QualityReport {
    pub passed: bool,
    pub det_score: f32,
    pub face_side_px: f32,
    pub blur: f32,
    pub luma_mean: f32,
    pub yaw: f32,
    pub pitch: f32,
    pub landmarks_ok: bool,
    pub reasons: Vec<String>,
}

pub fn laplacian_variance(gray: &GrayImage) -> f32 {
    let (w, h) = (gray.width(), gray.height());
    if w < 3 || h < 3 {
        return 0.0;
    }
    let mut sum = 0f64;
    let mut sum2 = 0f64;
    let mut n = 0u64;
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let c = gray.get_pixel(x, y)[0] as f32;
            let up = gray.get_pixel(x, y - 1)[0] as f32;
            let down = gray.get_pixel(x, y + 1)[0] as f32;
            let left = gray.get_pixel(x - 1, y)[0] as f32;
            let right = gray.get_pixel(x + 1, y)[0] as f32;
            let lap = up + down + left + right - 4.0 * c;
            sum += lap as f64;
            sum2 += (lap * lap) as f64;
            n += 1;
        }
    }
    if n == 0 {
        return 0.0;
    }
    let nf = n as f64;
    let mean = sum / nf;
    let var = sum2 / nf - mean * mean;
    var.max(0.0) as f32
}

/// 由 5 关键点估算 (yaw, pitch) 角度（度，启发式几何估算，非 3D 拟合）
/// 关键点顺序：0/1 双眼、2 鼻尖、3/4 嘴角（InsightFace 5 点约定）
pub fn estimate_pose(lm: &[[f32; 2]; 5]) -> (f32, f32) {
    let eye_mid = [(lm[0][0] + lm[1][0]) * 0.5, (lm[0][1] + lm[1][1]) * 0.5];
    let ex = lm[1][0] - lm[0][0];
    let ey = lm[1][1] - lm[0][1];
    let eye_dist = (ex * ex + ey * ey).sqrt();
    if !eye_dist.is_finite() || eye_dist < 1e-3 {
        return (0.0, 0.0);
    }
    let ux = ex / eye_dist;
    let uy = ey / eye_dist;
    let vx = -uy;
    let vy = ux; // 垂直向下
    let nose = [lm[2][0], lm[2][1]];
    let nx = nose[0] - eye_mid[0];
    let ny = nose[1] - eye_mid[1];
    let nose_u = nx * ux + ny * uy;
    let nose_v = nx * vx + ny * vy;
    let mouth_mid = [(lm[3][0] + lm[4][0]) * 0.5, (lm[3][1] + lm[4][1]) * 0.5];
    let mx = mouth_mid[0] - eye_mid[0];
    let my = mouth_mid[1] - eye_mid[1];
    let mouth_v = mx * vx + my * vy;
    let yaw = (2.0 * nose_u / eye_dist).clamp(-1.0, 1.0).asin().to_degrees();
    let pitch = if mouth_v > 0.05 * eye_dist {
        (nose_v / mouth_v - 0.5) * 90.0
    } else {
        0.0
    };
    (yaw, pitch)
}

fn clip_rect(bbox: &[f32; 4], w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    let x1 = bbox[0].max(0.0).min(w as f32) as u32;
    let y1 = bbox[1].max(0.0).min(h as f32) as u32;
    let x2 = bbox[2].max(0.0).min(w as f32) as u32;
    let y2 = bbox[3].max(0.0).min(h as f32) as u32;
    if x2 <= x1 + 2 || y2 <= y1 + 2 {
        None
    } else {
        Some((x1, y1, x2, y2))
    }
}

fn crop_gray(img: &RgbImage, bbox: &[f32; 4]) -> Option<GrayImage> {
    let (x1, y1, x2, y2) = clip_rect(bbox, img.width(), img.height())?;
    let mut g = GrayImage::new(x2 - x1, y2 - y1);
    for y in y1..y2 {
        for x in x1..x2 {
            let p = img.get_pixel(x, y);
            let v = luma_u8(p[0], p[1], p[2]).round().clamp(0.0, 255.0) as u8;
            g.put_pixel(x - x1, y - y1, image::Luma([v]));
        }
    }
    Some(g)
}

fn crop_mean_luma(img: &RgbImage, bbox: &[f32; 4]) -> f32 {
    let (x1, y1, x2, y2) = match clip_rect(bbox, img.width(), img.height()) {
        Some(r) => r,
        None => return 0.0,
    };
    let mut sum = 0f64;
    for y in y1..y2 {
        for x in x1..x2 {
            let p = img.get_pixel(x, y);
            sum += luma_u8(p[0], p[1], p[2]) as f64;
        }
    }
    (sum / ((x2 - x1) as f64 * (y2 - y1) as f64) / 255.0) as f32
}

/// original_roi：门控前原图（luma 用）；enhanced_roi：增强后图（blur 用）
pub fn assess(original_roi: &RgbImage, enhanced_roi: &RgbImage, hit: &FaceHit, cfg: &QualityConfig) -> QualityReport {
    let [x1, y1, x2, y2] = hit.bbox;
    let face_side_px = (x2 - x1).min(y2 - y1).max(0.0);
    let landmarks_ok = hit.landmarks.iter().all(|p| p[0].is_finite() && p[1].is_finite());
    let blur = crop_gray(enhanced_roi, &hit.bbox).map(|g| laplacian_variance(&g)).unwrap_or(0.0);
    let luma_mean = crop_mean_luma(original_roi, &hit.bbox);
    let (yaw, pitch) = if landmarks_ok { estimate_pose(&hit.landmarks) } else { (0.0, 0.0) };
    let mut reasons: Vec<String> = Vec::new();
    if !(hit.det_score >= cfg.min_det) {
        reasons.push("det_score".into());
    }
    if !(face_side_px >= cfg.min_face_px) {
        reasons.push("face_side_px".into());
    }
    if !(blur >= cfg.min_blur) {
        reasons.push("blur".into());
    }
    if !(luma_mean >= cfg.luma[0] && luma_mean <= cfg.luma[1]) {
        reasons.push("luma".into());
    }
    if !landmarks_ok {
        reasons.push("landmarks".into());
    } else {
        if !(yaw.abs() <= cfg.yaw) {
            reasons.push("yaw".into());
        }
        if !(pitch.abs() <= cfg.pitch) {
            reasons.push("pitch".into());
        }
    }
    QualityReport {
        passed: reasons.is_empty(),
        det_score: hit.det_score,
        face_side_px,
        blur,
        luma_mean,
        yaw,
        pitch,
        landmarks_ok,
        reasons,
    }
}
