//! SCRFD 人脸检测（InsightFace det_10g / det_500m，640 输入，letterbox，5 关键点）
use std::path::Path;
use std::sync::OnceLock;
use image::imageops::FilterType;
use image::RgbImage;
use ort::environment::Environment;
use ort::session::Session;
use ort::value::Tensor;
use crate::config::PerfConfig;
use crate::quality::FaceHit;

pub struct ScrfdDetector {
    session: Session,
    input_size: usize,
    score_thresh: f32,
    nms_iou: f32,
}

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

const BG: f32 = (0.0f32 - 127.5) / 128.0;

fn u8_norm() -> &'static [f32; 256] {
    static L: OnceLock<[f32; 256]> = OnceLock::new();
    L.get_or_init(|| {
        let mut l = [0f32; 256];
        for i in 0..256 {
            l[i] = (i as f32 - 127.5) / 128.0;
        }
        l
    })
}

impl ScrfdDetector {
    pub fn load(
        env: &Environment,
        model: &Path,
        input_size: usize,
        score_thresh: f32,
        nms_iou: f32,
        perf: &PerfConfig,
    ) -> Result<Self, String> {
        if !model.exists() {
            return Err(format!("detector model not found: {}", model.display()));
        }
        let intra = crate::resolve_det_intra_threads(perf);
        let session = crate::build_session(env, model, perf, intra)?;
        Ok(Self { session, input_size, score_thresh, nms_iou })
    }

    pub fn detect(&mut self, roi: &RgbImage) -> Result<Vec<FaceHit>, String> {
        let (w, h) = (roi.width(), roi.height());
        if w == 0 || h == 0 {
            return Ok(Vec::new());
        }
        let s = self.input_size;
        let sf = s as f32;
        let scale = sf / (w.max(h) as f32);
        let nw = ((w as f32 * scale).round() as u32).clamp(1, s as u32);
        let nh = ((h as f32 * scale).round() as u32).clamp(1, s as u32);
        let pad_x = (s as u32 - nw) / 2;
        let pad_y = (s as u32 - nh) / 2;

        // 整形缩放是恒等映射时跳过 resize + 拷贝；预取像素归一化 LUT，按平面顺序填充 NCHW
        let resized_storage;
        let resized: &RgbImage = if nw == w && nh == h {
            roi
        } else {
            resized_storage = image::imageops::resize(roi, nw, nh, FilterType::Triangle);
            &resized_storage
        };
        let plane = s * s;
        let mut inp = vec![BG; 3 * plane];
        let src = resized.as_raw();
        let nrm = u8_norm();
        let sw = nw as usize;
        let sh = nh as usize;
        let s_stride = s;
        let x_off = pad_x as usize;
        let y_off = pad_y as usize;
        let (r_plane, rest) = inp.split_at_mut(plane);
        let (g_plane, b_plane) = rest.split_at_mut(plane);
        for y in 0..sh {
            let srow = &src[y * sw * 3..(y + 1) * sw * 3];
            let row_off = (y + y_off) * s_stride + x_off;
            let r_row = &mut r_plane[row_off..row_off + sw];
            let g_row = &mut g_plane[row_off..row_off + sw];
            let b_row = &mut b_plane[row_off..row_off + sw];
            for x in 0..sw {
                let p = &srow[x * 3..x * 3 + 3];
                r_row[x] = nrm[p[0] as usize];
                g_row[x] = nrm[p[1] as usize];
                b_row[x] = nrm[p[2] as usize];
            }
        }
        let tensor = Tensor::from_array((vec![1usize, 3, s, s], inp)).map_err(e2s)?;
        let outputs = self.session.run(ort::inputs![tensor]).map_err(e2s)?;
        if outputs.len() != 9 {
            return Err(format!("SCRFD 期望 9 个输出（score×3,bbox×3,kps×3），实际 {}", outputs.len()));
        }
        let strides = [8usize, 16, 32];
        let expect = |stride: usize, mult: usize| (s / stride) * (s / stride) * 2 * mult;

        // 规范布局校验：outputs[0..3]=score_{8,16,32}，[3..6]=bbox，[6..9]=kps
        for (i, stride) in strides.iter().enumerate() {
            let sc: &[f32] = outputs[i].try_extract_tensor::<f32>().map_err(e2s)?.1;
            let bb: &[f32] = outputs[3 + i].try_extract_tensor::<f32>().map_err(e2s)?.1;
            let kp: &[f32] = outputs[6 + i].try_extract_tensor::<f32>().map_err(e2s)?.1;
            if sc.len() != expect(*stride, 1) || bb.len() != expect(*stride, 4) || kp.len() != expect(*stride, 10) {
                return Err(format!(
                    "SCRFD 输出布局不符合预期 stride={stride}: score={} bbox={} kps={}",
                    sc.len(),
                    bb.len(),
                    kp.len()
                ));
            }
        }

        let mut hits: Vec<FaceHit> = Vec::new();
        for (i, stride) in strides.iter().enumerate() {
            let stride = *stride;
            let st = stride as f32;
            let grid = s / stride;
            let n = expect(stride, 1);
            let sc: &[f32] = outputs[i].try_extract_tensor::<f32>().map_err(e2s)?.1;
            let bb: &[f32] = outputs[3 + i].try_extract_tensor::<f32>().map_err(e2s)?.1;
            let kp: &[f32] = outputs[6 + i].try_extract_tensor::<f32>().map_err(e2s)?.1;
            for ai in 0..n {
                let score = sc[ai];
                if !score.is_finite() || score < self.score_thresh {
                    continue;
                }
                let cell = ai / 2; // 每个位置 num_anchors=2（中心重复排列）
                let gx = (cell % grid) as f32;
                let gy = (cell / grid) as f32;
                let cx = gx * st;
                let cy = gy * st;
                let b = &bb[ai * 4..ai * 4 + 4];
                let x1 = cx - b[0] * st;
                let y1 = cy - b[1] * st;
                let x2 = cx + b[2] * st;
                let y2 = cy + b[3] * st;
                let map_x = |v: f32| (v - pad_x as f32) / scale;
                let map_y = |v: f32| (v - pad_y as f32) / scale;
                let mut lm = [[0f32; 2]; 5];
                for k in 0..5 {
                    let kx = cx + kp[ai * 10 + k * 2] * st;
                    let ky = cy + kp[ai * 10 + k * 2 + 1] * st;
                    lm[k] = [map_x(kx), map_y(ky)];
                }
                hits.push(FaceHit {
                    bbox: [map_x(x1), map_y(y1), map_x(x2), map_y(y2)],
                    det_score: score,
                    landmarks: lm,
                });
            }
        }

        hits.sort_by(|a, b| b.det_score.partial_cmp(&a.det_score).unwrap_or(std::cmp::Ordering::Equal));
        let mut kept: Vec<FaceHit> = Vec::new();
        for h in hits {
            if kept.iter().all(|k| iou(&k.bbox, &h.bbox) <= self.nms_iou) {
                kept.push(h);
            }
        }
        Ok(kept)
    }
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let ix1 = a[0].max(b[0]);
    let iy1 = a[1].max(b[1]);
    let ix2 = a[2].min(b[2]);
    let iy2 = a[3].min(b[3]);
    let inter = (ix2 - ix1).max(0.0) * (iy2 - iy1).max(0.0);
    let aa = (a[2] - a[0]).max(0.0) * (a[3] - a[1]).max(0.0);
    let ba = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
    let u = aa + ba - inter;
    if u <= 0.0 || !u.is_finite() {
        0.0
    } else {
        inter / u
    }
}
