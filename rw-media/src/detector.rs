//! YOLOv8n 人体检测（ort 2.0.0-rc.15 load-dynamic，640 letterbox，只取 person=class 0）。

use std::path::Path;

use image::imageops::FilterType;
use image::RgbImage;
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;

use crate::capture::Frame;

#[derive(Debug, Clone)]
pub struct DetectorConfig {
    pub onnx_model: String,
    pub imgsz: usize,
    pub conf: f32,
    pub iou: f32,
    pub threads: usize,
    pub trigger_frames: usize,
}

impl Default for DetectorConfig {
    fn default() -> Self {
        Self {
            onnx_model: "models/yolov8n.onnx".into(),
            imgsz: 640,
            conf: 0.55,
            iou: 0.45,
            threads: 2,
            trigger_frames: 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Detection {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub conf: f32,
}

pub const PERSON_CLASS: usize = 0;
const CHANNEL_LIKE: [usize; 3] = [84, 85, 116];

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 同目录 `onnxruntime.dll` 自动发现：仅当未设 ORT_DYLIB_PATH 且 exe 同目录存在该 dll 时返回路径。
pub fn discover_dylib_path(env_value: Option<&str>, exe_dir: &Path) -> Option<std::path::PathBuf> {
    if env_value.map(|s| !s.trim().is_empty()).unwrap_or(false) {
        return None;
    }
    let cand = exe_dir.join("onnxruntime.dll");
    if cand.is_file() { Some(cand) } else { None }
}

/// 初始化 ORT 环境（与 rw-vision 同一 load-dynamic 思路：优先 ORT_DYLIB_PATH，
/// 其次 exe 同目录的 onnxruntime.dll，否则按默认搜索）。
pub fn init_environment() -> Result<Environment, String> {
    let env_val = std::env::var("ORT_DYLIB_PATH").ok();
    let builder = match env_val.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(p) => ort::init_from(p).map_err(|e| format!("load onnxruntime from {p}: {e}"))?,
        None => {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()));
            match exe_dir.as_deref().and_then(|d| discover_dylib_path(None, d)) {
                Some(p) => {
                    let ps = p.to_string_lossy().into_owned();
                    ort::init_from(ps.as_str())
                        .map_err(|e| format!("load onnxruntime from {ps}: {e}"))?
                }
                None => ort::init(),
            }
        }
    };
    builder.with_name("rw-media").build().map_err(e2s)
}

/// letterbox 参数：等比缩放 + 居中补边（返回 nw, nh, dx, dy, scale）。
pub fn letterbox_params(fw: usize, fh: usize, size: usize) -> Result<(usize, usize, usize, usize, f32), String> {
    if fw == 0 || fh == 0 {
        return Err("空画面无法缩放".into());
    }
    let scale = (size as f32 / fw as f32).min(size as f32 / fh as f32);
    let nw = ((fw as f32 * scale).round() as usize).clamp(1, size);
    let nh = ((fh as f32 * scale).round() as usize).clamp(1, size);
    Ok((nw, nh, (size - nw) / 2, (size - nh) / 2, scale))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputLayout {
    pub channels: usize,
    pub candidates: usize,
    pub transposed: bool,
}

/// 统一 YOLOv8 输出布局：支持 (1, 84, N) 与 (1, N, 84)。
pub fn output_layout(shape: &[usize]) -> Result<OutputLayout, String> {
    let two = match shape.len() {
        3 if shape[0] == 1 => [shape[1], shape[2]],
        2 => [shape[0], shape[1]],
        _ => return Err(format!("不认识的模型输出形状: {:?}", shape)),
    };
    let like = |n: usize| CHANNEL_LIKE.contains(&n);
    let transposed = if like(two[0]) && !like(two[1]) {
        true
    } else if like(two[1]) {
        false
    } else {
        two[0] < two[1] && two[1] > 128
    };
    let (channels, candidates) = if transposed {
        (two[0], two[1])
    } else {
        (two[1], two[0])
    };
    Ok(OutputLayout { channels, candidates, transposed })
}

/// 把 YOLOv8 输出解成原图坐标框（只取 person 类 = channel 4）。
pub fn decode_yolov8(
    shape: &[usize],
    data: &[f32],
    conf_thres: f32,
    scale: f32,
    pad_x: usize,
    pad_y: usize,
    frame_w: usize,
    frame_h: usize,
) -> Result<(Vec<[f32; 4]>, Vec<f32>), String> {
    let layout = output_layout(shape)?;
    if layout.channels < 5 {
        return Ok((Vec::new(), Vec::new()));
    }
    if layout.channels * layout.candidates != data.len() {
        return Err(format!(
            "输出元素数不符: {}x{} vs {}",
            layout.channels,
            layout.candidates,
            data.len()
        ));
    }
    let get = |cand: usize, ch: usize| -> f32 {
        if layout.transposed {
            data[ch * layout.candidates + cand]
        } else {
            data[cand * layout.channels + ch]
        }
    };
    let mut boxes = Vec::new();
    let mut scores = Vec::new();
    let (fw, fh) = (frame_w as f32, frame_h as f32);
    for cand in 0..layout.candidates {
        let score = get(cand, 4 + PERSON_CLASS);
        if !score.is_finite() || score < conf_thres {
            continue;
        }
        let (cx, cy, bw, bh) = (get(cand, 0), get(cand, 1), get(cand, 2), get(cand, 3));
        let x1 = ((cx - bw / 2.0 - pad_x as f32) / scale).clamp(0.0, fw);
        let y1 = ((cy - bh / 2.0 - pad_y as f32) / scale).clamp(0.0, fh);
        let x2 = ((cx + bw / 2.0 - pad_x as f32) / scale).clamp(0.0, fw);
        let y2 = ((cy + bh / 2.0 - pad_y as f32) / scale).clamp(0.0, fh);
        if x2 - x1 >= 1.0 && y2 - y1 >= 1.0 {
            boxes.push([x1, y1, x2, y2]);
            scores.push(score);
        }
    }
    Ok((boxes, scores))
}

pub fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let ix1 = a[0].max(b[0]);
    let iy1 = a[1].max(b[1]);
    let ix2 = a[2].min(b[2]);
    let iy2 = a[3].min(b[3]);
    let inter = (ix2 - ix1).max(0.0) * (iy2 - iy1).max(0.0);
    let aa = (a[2] - a[0]).max(0.0) * (a[3] - a[1]).max(0.0);
    let ba = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
    let u = aa + ba - inter;
    if u <= 0.0 || !u.is_finite() { 0.0 } else { inter / u }
}

/// 标准贪心 NMS，返回保留索引（按分数从高到低）。
pub fn nms(boxes: &[[f32; 4]], scores: &[f32], iou_thres: f32) -> Vec<usize> {
    let n = boxes.len().min(scores.len());
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&i, &j| scores[j].partial_cmp(&scores[i]).unwrap_or(std::cmp::Ordering::Equal));
    let mut suppressed = vec![false; n];
    let mut keep = Vec::new();
    for &i in &order {
        if suppressed[i] {
            continue;
        }
        keep.push(i);
        for &j in &order {
            if j != i && !suppressed[j] && iou(&boxes[i], &boxes[j]) > iou_thres {
                suppressed[j] = true;
            }
        }
    }
    keep
}

pub struct YoloDetector {
    session: Session,
    imgsz: usize,
    conf: f32,
    iou: f32,
    _env: Environment,
}

impl YoloDetector {
    /// 显式全量图优化 + intra 线程 + 顺序执行/禁自旋（对齐 rw-vision 的会话构建思路）。
    pub fn load(
        env: Environment,
        model: &Path,
        imgsz: usize,
        conf: f32,
        iou: f32,
        intra_threads: usize,
    ) -> Result<Self, String> {
        if !model.exists() {
            return Err(format!("找不到 ONNX 模型 {}", model.display()));
        }
        let session = Session::builder(&env)
            .map_err(e2s)?
            .with_optimization_level(GraphOptimizationLevel::All)
            .map_err(e2s)?
            .with_intra_threads(intra_threads.max(1))
            .map_err(e2s)?
            .with_inter_threads(1)
            .map_err(e2s)?
            .with_parallel_execution(false)
            .map_err(e2s)?
            .with_intra_op_spinning(false)
            .map_err(e2s)?
            .with_inter_op_spinning(false)
            .map_err(e2s)?
            .commit_from_file(model)
            .map_err(|e| format!("load {}: {e}", model.display()))?;
        Ok(Self { session, imgsz: imgsz.max(32), conf, iou, _env: env })
    }

    pub fn detect(&mut self, frame: &Frame) -> Result<Vec<Detection>, String> {
        let (w, h) = (frame.width, frame.height);
        if w == 0 || h == 0 {
            return Err("空画面无法检测".into());
        }
        if frame.rgb.len() != w * h * 3 {
            return Err(format!("frame rgb 长度不符: {} != {}x{}x3", frame.rgb.len(), w, h));
        }
        let s = self.imgsz;
        let (nw, nh, dx, dy, scale) = letterbox_params(w, h, s)?;
        let img = RgbImage::from_raw(w as u32, h as u32, frame.rgb.clone())
            .ok_or_else(|| "frame 尺寸非法".to_string())?;
        let resized = image::imageops::resize(&img, nw as u32, nh as u32, FilterType::Triangle);
        let plane = s * s;
        let mut inp = vec![114.0f32 / 255.0; 3 * plane];
        let src = resized.as_raw();
        for y in 0..nh {
            for x in 0..nw {
                let off = (y * nw + x) * 3;
                let idx = (y + dy) * s + (x + dx);
                inp[idx] = src[off] as f32 / 255.0;
                inp[plane + idx] = src[off + 1] as f32 / 255.0;
                inp[2 * plane + idx] = src[off + 2] as f32 / 255.0;
            }
        }
        let tensor = Tensor::from_array((vec![1usize, 3, s, s], inp)).map_err(e2s)?;
        let outputs = self.session.run(ort::inputs![tensor]).map_err(e2s)?;
        let (_shape, data) = outputs[0].try_extract_tensor::<f32>().map_err(e2s)?;
        // YOLOv8n COCO 80 类标准导出：channel-first (1, 84, 候选数)，候选数 = 各 stride 网格之和
        let grid = (s / 8) * (s / 8) + (s / 16) * (s / 16) + (s / 32) * (s / 32);
        let (boxes, scores) = decode_yolov8(&[1, 84, grid], data, self.conf, scale, dx, dy, w, h)?;
        let keep = nms(&boxes, &scores, self.iou);
        Ok(keep
            .into_iter()
            .map(|i| Detection {
                x1: boxes[i][0],
                y1: boxes[i][1],
                x2: boxes[i][2],
                y2: boxes[i][3],
                conf: scores[i],
            })
            .collect())
    }
}

/// 连续帧确认：连续 `trigger_frames` 帧命中 person 才算进入；中间断了重计。
/// 同一次连续在场只触发一次；人离开（`has_person=false`）即清除 `triggered` 重新布防，配合 cooldown 实现「人走后再进可触发」。
#[derive(Debug, Clone)]
pub struct TriggerTracker {
    trigger_frames: usize,
    streak: usize,
    triggered: bool,
}

impl TriggerTracker {
    pub fn new(trigger_frames: usize) -> Self {
        Self { trigger_frames: trigger_frames.max(1), streak: 0, triggered: false }
    }

    /// 返回 true 表示本次 observe 正好完成确认触发（同一次连续在场只触发一次；人离开 observe(false) 或 reset 后可再次触发）。
    pub fn observe(&mut self, has_person: bool) -> bool {
        if !has_person {
            self.streak = 0;
            self.triggered = false;
            return false;
        }
        self.streak += 1;
        if !self.triggered && self.streak >= self.trigger_frames {
            self.triggered = true;
            return true;
        }
        false
    }

    pub fn reset(&mut self) {
        self.streak = 0;
        self.triggered = false;
    }

    pub fn streak(&self) -> usize {
        self.streak
    }

    pub fn triggered(&self) -> bool {
        self.triggered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_keeps_aspect_ratio() {
        assert_eq!(letterbox_params(1280, 720, 640).unwrap(), (640, 360, 0, 140, 0.5));
        assert_eq!(letterbox_params(480, 640, 640).unwrap(), (480, 640, 80, 0, 1.0));
        assert!(letterbox_params(0, 10, 640).is_err());
    }

    #[test]
    fn layout_handles_both_orientations() {
        let a = output_layout(&[1, 84, 200]).unwrap();
        assert_eq!((a.channels, a.candidates, a.transposed), (84, 200, true));
        let b = output_layout(&[1, 200, 84]).unwrap();
        assert_eq!((b.channels, b.candidates, b.transposed), (84, 200, false));
    }

    #[test]
    fn decode_maps_person_and_ignores_other_classes() {
        let cands = 200usize;
        let mut data = vec![0f32; 84 * cands];
        let mut put = |cand: usize, ch: usize, v: f32| data[ch * cands + cand] = v;
        put(5, 0, 320.0);
        put(5, 1, 320.0);
        put(5, 2, 100.0);
        put(5, 3, 200.0);
        put(5, 4, 0.9);
        put(6, 5, 0.97); // class 1（非 person）高分应被忽略
        put(7, 0, 320.0);
        put(7, 1, 320.0);
        put(7, 2, 100.0);
        put(7, 3, 200.0);
        put(7, 4, 0.2); // 低置信 person 应被过滤
        let (boxes, scores) = decode_yolov8(&[1, 84, cands], &data, 0.55, 0.5, 0, 140, 1280, 720).unwrap();
        assert_eq!(boxes.len(), 1);
        assert!((boxes[0][0] - 540.0).abs() < 1e-3);
        assert!((boxes[0][1] - 160.0).abs() < 1e-3);
        assert!((boxes[0][2] - 740.0).abs() < 1e-3);
        assert!((boxes[0][3] - 560.0).abs() < 1e-3);
        assert!((scores[0] - 0.9).abs() < 1e-6);
    }

    #[test]
    fn decode_clips_to_frame_and_drops_degenerate() {
        let cands = 10usize;
        let mut data = vec![0f32; 84 * cands];
        data[0 * cands + 0] = 10.0;
        data[1 * cands + 0] = 20.0;
        data[2 * cands + 0] = 100.0;
        data[3 * cands + 0] = 100.0;
        data[4 * cands + 0] = 0.8;
        data[0 * cands + 1] = 200.0;
        data[1 * cands + 1] = 200.0;
        data[2 * cands + 1] = 10.0;
        data[3 * cands + 1] = 10.0;
        data[4 * cands + 1] = 0.8;
        let (boxes, _) = decode_yolov8(&[1, 84, cands], &data, 0.55, 1.0, 0, 0, 100, 100).unwrap();
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0], [0.0, 0.0, 60.0, 70.0]);
    }

    #[test]
    fn nms_suppresses_overlap_and_keeps_disjoint() {
        let boxes = [[0.0, 0.0, 10.0, 10.0], [1.0, 1.0, 10.0, 10.0], [50.0, 50.0, 60.0, 60.0]];
        let scores = [0.9, 0.8, 0.7];
        assert_eq!(nms(&boxes, &scores, 0.45), vec![0, 2]);
        assert!(nms(&[], &[], 0.45).is_empty());
    }

    #[test]
    fn trigger_requires_consecutive_hits() {
        let mut t = TriggerTracker::new(3);
        assert!(!t.observe(true));
        assert!(!t.observe(true));
        assert!(!t.observe(false));
        assert_eq!(t.streak(), 0);
        assert!(!t.observe(true));
        assert!(!t.observe(true));
        assert!(t.observe(true));
        assert!(!t.observe(true));
        assert!(t.triggered());
        t.reset();
        assert!(!t.observe(true));
        assert!(!t.observe(true));
        assert!(t.observe(true));
    }

    #[test]
    fn trigger_rearms_after_person_leaves_even_after_cooldown_suppressed_entry() {
        let mut t = TriggerTracker::new(3);
        // 首次触发（watcher 收到 entered 后会 reset）
        assert!(!t.observe(true));
        assert!(!t.observe(true));
        assert!(t.observe(true));
        assert!(t.triggered());
        t.reset();

        // 冷却期内人未走又连续 3 帧命中：tracker 内部 entered 再次置位，但 cooldown 拦截不 reset
        assert!(!t.observe(true));
        assert!(!t.observe(true));
        assert!(t.observe(true), "第 3 帧 tracker 内部会置 triggered");
        assert!(t.triggered(), "cooldown 拦截时 triggered 保持 true");

        // 随后人离开至少 1 帧 → 必须解除 triggered 重新布防
        assert!(!t.observe(false));
        assert!(!t.triggered(), "人离开 observe(false) 应清除 triggered 防自锁");

        // 再次进入连续 3 帧 → 必须重新返回 true（人走后再进可触发）
        assert!(!t.observe(true));
        assert!(!t.observe(true));
        assert!(t.observe(true), "人离开再进入后连续 3 帧必须重新触发");

        // 人一直在场不重复触发，直到下一次离开
        assert!(!t.observe(true));
        assert!(!t.observe(false));
        assert!(!t.observe(true));
        assert!(!t.observe(true));
        assert!(t.observe(true));
    }
}
