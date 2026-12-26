//! 静止门控：画面没变化就不跑模型（移植旧 `roomwatch/gate.py` 语义）。
//!
//! 为什么需要：空房间绝大多数时间画面是静的，每帧都推理会让小主机 CPU 吃满。
//!
//! 正确性边界（旧版 F.2）：门控不能把「站着不动的人」滤掉，三道保险：
//! 1. 调用方在 busy（正在录像 / 刚检测到人后的 idle_grace 窗口内）传 `busy=true`，
//!    此时**无条件推理**；`is_busy()` 给出这层判断的可测实现。
//! 2. 空闲时每隔 `force_every_seconds` 至少强制推理一次，站着不动的人最多约 3 秒被发现。
//! 3. 门控只决定「要不要跑模型」，不改变检测结果本身的语义。
//!
//! 与旧版的差异：缩略图缩放用 `FilterType::Triangle` 近似旧 `cv2.INTER_AREA`，灰度用
//! Rec.601 系数，5x5 高斯用可分离核 [1,4,6,4,1]/16。阈值语义保持一致：
//! 灰度差 `> diff_threshold` 的像素占比 `>= min_changed_ratio` 才算「画面变了」。

use image::imageops::FilterType;
use image::RgbImage;

use crate::capture::Frame;

#[derive(Debug, Clone)]
pub struct GateConfig {
    pub enabled: bool,
    pub width: usize,
    /// 灰度差超过这个值才算「变了」；摄像头噪声通常 2~6，12 能滤掉。
    pub diff_threshold: i32,
    /// 变化像素占比达到这个值才唤醒。0.4% 约等于 160x90 里 58 个像素。
    pub min_changed_ratio: f32,
    /// 再静也至少每隔这么久推理一次（站着不动的人靠这个发现）。
    pub force_every_seconds: f64,
    /// 刚检测到人后的全速推理窗口。
    pub idle_grace_seconds: f64,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            width: 160,
            diff_threshold: 12,
            min_changed_ratio: 0.004,
            force_every_seconds: 3.0,
            idle_grace_seconds: 4.0,
        }
    }
}

/// `busy` 判定：录像中，或距上次检测到人不足 `idle_grace_seconds`。
pub fn is_busy(recording: bool, last_detection_at: Option<f64>, now_s: f64, idle_grace_seconds: f64) -> bool {
    recording
        || last_detection_at
            .map(|t| (now_s - t) < idle_grace_seconds)
            .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GateStats {
    pub inferred: u64,
    pub skipped: u64,
    pub motion_hits: u64,
    pub skip_ratio: f32,
}

pub struct MotionGate {
    cfg: GateConfig,
    prev: Option<(usize, usize, Vec<f32>)>,
    first: bool,
    last_infer_at: f64,
    last_moved: bool,
    pub inferred: u64,
    pub skipped: u64,
    pub motion_hits: u64,
}

impl MotionGate {
    pub fn new(cfg: GateConfig) -> Self {
        Self {
            cfg,
            prev: None,
            first: true,
            last_infer_at: 0.0,
            last_moved: false,
            inferred: 0,
            skipped: 0,
            motion_hits: 0,
        }
    }

    pub fn config(&self) -> &GateConfig {
        &self.cfg
    }

    /// 返回变化像素占比 0~1。第一帧（或构图变化）视为全画面变化（返回 1.0 并标记 first）。
    pub fn motion_ratio(&mut self, frame: &Frame) -> f32 {
        let (cw, ch, cur) = small_gray(frame, self.cfg.width);
        let prev = self.prev.replace((cw, ch, cur));
        match prev {
            None => {
                self.first = true;
                1.0
            }
            Some((pw, ph, _)) if pw != cw || ph != ch => {
                self.first = true;
                1.0
            }
            Some((_, _, pbuf)) => {
                self.first = false;
                let cur = &self.prev.as_ref().expect("prev 刚写入").2;
                let thr = self.cfg.diff_threshold as f32;
                let mut changed = 0usize;
                for (a, b) in cur.iter().zip(pbuf.iter()) {
                    if (a - b).abs() > thr {
                        changed += 1;
                    }
                }
                changed as f32 / (cw * ch) as f32
            }
        }
    }

    /// now_s 用单调时钟秒，只用于比较间隔。第一帧必须推理。
    pub fn should_infer(&mut self, frame: &Frame, now_s: f64, busy: bool) -> bool {
        let ratio = self.motion_ratio(frame);
        let first = self.first;
        let moved = ratio >= self.cfg.min_changed_ratio && !first;
        self.last_moved = moved;
        if moved {
            self.motion_hits += 1;
        }
        let due = (now_s - self.last_infer_at) >= self.cfg.force_every_seconds;
        if !self.cfg.enabled || busy || first || moved || due {
            self.last_infer_at = now_s;
            self.inferred += 1;
            return true;
        }
        self.skipped += 1;
        false
    }

    /// 最近一次 should_infer 是否由「真实画面运动」触发（排除首帧/强制定时/busy）。
    pub fn last_moved(&self) -> bool {
        self.last_moved
    }

    /// 摄像头重连后画面尺寸可能变了，丢掉旧参考帧。
    pub fn reset(&mut self) {
        self.prev = None;
        self.first = true;
    }

    pub fn stats(&self) -> GateStats {
        let total = self.inferred + self.skipped;
        GateStats {
            inferred: self.inferred,
            skipped: self.skipped,
            motion_hits: self.motion_hits,
            skip_ratio: if total > 0 {
                self.skipped as f32 / total as f32
            } else {
                0.0
            },
        }
    }
}

/// 缩小 → 灰度 → 5x5 高斯模糊。返回 (w, h, 模糊灰度)。
fn small_gray(frame: &Frame, target_w: usize) -> (usize, usize, Vec<f32>) {
    let w = frame.width.max(1);
    let h = frame.height.max(1);
    let tw = target_w.max(1);
    let th = (((h as f32) * (tw as f32 / w as f32)).round() as usize).max(1);
    let Some(img) = RgbImage::from_raw(w as u32, h as u32, frame.rgb.clone()) else {
        return (tw, th, vec![0.0; tw * th]);
    };
    let small = image::imageops::resize(&img, tw as u32, th as u32, FilterType::Triangle);
    let mut gray = vec![0f32; tw * th];
    for (i, px) in small.pixels().enumerate() {
        let p = px.0;
        gray[i] = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
    }
    (tw, th, gaussian_blur_5(&gray, tw, th))
}

fn gaussian_blur_5(src: &[f32], w: usize, h: usize) -> Vec<f32> {
    let k = [1.0f32, 4.0, 6.0, 4.0, 1.0];
    let mut tmp = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0.0f32;
            for (i, kv) in k.iter().enumerate() {
                let xx = (x as isize + i as isize - 2).clamp(0, w as isize - 1) as usize;
                acc += src[y * w + xx] * *kv;
            }
            tmp[y * w + x] = acc / 16.0;
        }
    }
    let mut out = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0.0f32;
            for (i, kv) in k.iter().enumerate() {
                let yy = (y as isize + i as isize - 2).clamp(0, h as isize - 1) as usize;
                acc += tmp[yy * w + x] * *kv;
            }
            out[y * w + x] = acc / 16.0;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: usize, h: usize, rgb: [u8; 3]) -> Frame {
        let mut data = vec![0u8; w * h * 3];
        for px in data.chunks_exact_mut(3) {
            px.copy_from_slice(&rgb);
        }
        Frame { rgb: data, width: w, height: h, ts_ms: 0 }
    }

    fn paint(frame: &mut Frame, x0: usize, y0: usize, pw: usize, ph: usize, rgb: [u8; 3]) {
        for y in y0..(y0 + ph).min(frame.height) {
            for x in x0..(x0 + pw).min(frame.width) {
                let off = (y * frame.width + x) * 3;
                frame.rgb[off..off + 3].copy_from_slice(&rgb);
            }
        }
    }

    #[test]
    fn first_frame_always_inferred_without_motion_hit() {
        let mut gate = MotionGate::new(GateConfig::default());
        let a = solid(160, 90, [0, 0, 0]);
        assert!(gate.should_infer(&a, 0.0, false));
        assert_eq!(gate.motion_hits, 0);
        assert_eq!(gate.inferred, 1);
        assert_eq!(gate.skipped, 0);
    }

    #[test]
    fn static_frame_skipped_within_force_interval() {
        let mut gate = MotionGate::new(GateConfig::default());
        let a = solid(160, 90, [20, 20, 20]);
        assert!(gate.should_infer(&a, 0.0, false));
        assert!(!gate.should_infer(&a, 0.1, false));
        assert!(!gate.should_infer(&a, 2.9, false));
        assert_eq!(gate.skipped, 2);
        assert_eq!(gate.inferred, 1);
    }

    #[test]
    fn moved_frame_wakes_gate() {
        let mut gate = MotionGate::new(GateConfig::default());
        let a = solid(160, 90, [0, 0, 0]);
        let b = solid(160, 90, [255, 255, 255]);
        assert!(gate.should_infer(&a, 0.0, false));
        assert!(gate.should_infer(&b, 0.1, false));
        assert_eq!(gate.motion_hits, 1);
        assert!(gate.last_moved());
        assert_eq!(gate.stats().inferred, 2);
    }

    #[test]
    fn noise_below_diff_threshold_does_not_wake() {
        let mut gate = MotionGate::new(GateConfig::default());
        let a = solid(160, 90, [100, 100, 100]);
        let b = solid(160, 90, [103, 103, 103]);
        assert!(gate.should_infer(&a, 0.0, false));
        assert!(!gate.should_infer(&b, 0.1, false));
        assert_eq!(gate.motion_hits, 0);
    }

    #[test]
    fn tiny_region_below_ratio_does_not_wake() {
        let mut cfg = GateConfig::default();
        cfg.min_changed_ratio = 0.01; // 1% of 160x90 = 144 px
        let mut gate = MotionGate::new(cfg);
        let a = solid(160, 90, [0, 0, 0]);
        let mut b = a.clone();
        paint(&mut b, 10, 10, 4, 4, [255, 255, 255]);
        assert!(gate.should_infer(&a, 0.0, false));
        assert!(!gate.should_infer(&b, 0.1, false));
        assert_eq!(gate.motion_hits, 0);
    }

    #[test]
    fn force_every_triggers_on_static_scene() {
        let mut gate = MotionGate::new(GateConfig::default());
        let a = solid(160, 90, [50, 50, 50]);
        assert!(gate.should_infer(&a, 0.0, false));
        assert!(!gate.should_infer(&a, 2.9, false));
        assert!(gate.should_infer(&a, 3.0, false));
        assert_eq!(gate.inferred, 2);
        assert_eq!(gate.skipped, 1);
    }

    #[test]
    fn busy_bypasses_gate_for_still_person() {
        let mut gate = MotionGate::new(GateConfig::default());
        let a = solid(160, 90, [30, 30, 30]);
        assert!(gate.should_infer(&a, 0.0, false));
        assert!(!gate.should_infer(&a, 0.1, false));
        // 录像中 / 刚检测到人：即使画面完全静止也无条件推理（F.2）
        assert!(gate.should_infer(&a, 0.2, true));
        assert_eq!(gate.inferred, 2);
    }

    #[test]
    fn disabled_gate_always_infers() {
        let mut cfg = GateConfig::default();
        cfg.enabled = false;
        let mut gate = MotionGate::new(cfg);
        let a = solid(160, 90, [0, 0, 0]);
        assert!(gate.should_infer(&a, 0.0, false));
        assert!(gate.should_infer(&a, 0.1, false));
        assert_eq!(gate.inferred, 2);
        assert_eq!(gate.skipped, 0);
    }

    #[test]
    fn reset_treats_next_frame_as_first() {
        let mut gate = MotionGate::new(GateConfig::default());
        let a = solid(160, 90, [0, 0, 0]);
        assert!(gate.should_infer(&a, 0.0, false));
        gate.reset();
        assert!(gate.should_infer(&a, 0.1, false));
        assert_eq!(gate.motion_hits, 0);
        assert_eq!(gate.inferred, 2);
    }

    #[test]
    fn busy_helper_matches_watcher_semantics() {
        assert!(is_busy(true, None, 100.0, 4.0));
        assert!(is_busy(false, Some(10.0), 12.0, 4.0));
        assert!(!is_busy(false, Some(10.0), 15.0, 4.0));
        assert!(!is_busy(false, None, 15.0, 4.0));
    }
}
