use std::path::Path;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub vision: VisionConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionConfig {
    pub models: ModelsConfig,
    pub detect: DetectConfig,
    pub low_light: LowLightConfig,
    pub quality: QualityConfig,
    pub thresholds: Thresholds,
    pub multi_frame: MultiFrameConfig,
    pub stranger: StrangerConfig,
    /// P1.5 性能相关（全部有默认值；缺省时按自动策略）
    pub perf: PerfConfig,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            models: ModelsConfig::default(),
            detect: DetectConfig::default(),
            low_light: LowLightConfig::default(),
            quality: QualityConfig::default(),
            thresholds: Thresholds::default(),
            multi_frame: MultiFrameConfig::default(),
            stranger: StrangerConfig::default(),
            perf: PerfConfig::default(),
        }
    }
}

/// 推理/预处理线程与执行模式（P1.5 新增；键缺省取默认值，旧配置不受影响）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PerfConfig {
    /// ORT 会话 intra-op 线程数；0 = 自动（逻辑核数，上限 16）
    pub intra_threads: usize,
    /// 检测器单独覆盖 intra-op 线程数；0 = 跟随 intra_threads
    pub det_intra_threads: usize,
    /// 识别器单独覆盖 intra-op 线程数；0 = 跟随 intra_threads（小模型并行收益低，通常设较小值）
    pub rec_intra_threads: usize,
    /// ORT 会话 inter-op 线程数；0 = 自动（1）
    pub inter_threads: usize,
    /// 允许 ORT 工作线程空闲自旋（默认 false：避免与其它进程抢核）
    pub spin: bool,
    /// ORT 并行图执行（默认 false：单分支顺序网络更适合顺序执行）
    pub parallel_execution: bool,
    /// prepare 阶段 rayon 线程数；0 = 自动（rayon 默认）
    pub prepare_threads: usize,
}

impl Default for PerfConfig {
    fn default() -> Self {
        Self {
            intra_threads: 0,
            det_intra_threads: 0,
            rec_intra_threads: 0,
            inter_threads: 0,
            spin: false,
            parallel_execution: false,
            prepare_threads: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsConfig {
    pub det: String,
    pub rec: String,
    pub lite_det: String,
    pub lite_rec: String,
    pub tier: String,
}
impl Default for ModelsConfig {
    fn default() -> Self {
        Self {
            det: "models/det_10g.onnx".into(),
            rec: "models/w600k_r50.onnx".into(),
            lite_det: "models/det_500m.onnx".into(),
            lite_rec: "models/w600k_mbf.onnx".into(),
            tier: "auto".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DetectConfig {
    pub score_thresh: f32,
    pub nms_iou: f32,
    pub input_size: usize,
}
impl Default for DetectConfig {
    fn default() -> Self {
        Self { score_thresh: 0.40, nms_iou: 0.40, input_size: 640 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LowLightConfig {
    pub enabled: bool,
    pub target_luma: f32,
    pub clahe_clip: f32,
    pub max_gain: f32,
    pub denoise: bool,
    pub sharpen: bool,
}
impl Default for LowLightConfig {
    fn default() -> Self {
        Self { enabled: true, target_luma: 0.45, clahe_clip: 2.0, max_gain: 3.0, denoise: true, sharpen: false }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct QualityConfig {
    pub min_det: f32,
    pub min_face_px: f32,
    pub min_blur: f32,
    pub luma: [f32; 2],
    pub yaw: f32,
    pub pitch: f32,
}
impl Default for QualityConfig {
    fn default() -> Self {
        Self { min_det: 0.65, min_face_px: 48.0, min_blur: 80.0, luma: [0.18, 0.90], yaw: 40.0, pitch: 30.0 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    pub high: f32,
    pub low: f32,
    pub cluster: f32,
}
impl Default for Thresholds {
    fn default() -> Self {
        Self { high: 0.42, low: 0.30, cluster: 0.50 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MultiFrameConfig {
    pub window_ms: u64,
    pub top_k: usize,
}
impl Default for MultiFrameConfig {
    fn default() -> Self {
        Self { window_ms: 2500, top_k: 3 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StrangerConfig {
    pub prompt_after_hits: u32,
    pub hit_dedup_seconds: u64,
}
impl Default for StrangerConfig {
    fn default() -> Self {
        Self { prompt_after_hits: 3, hit_dedup_seconds: 30 }
    }
}

impl VisionConfig {
    /// 解析 YAML（`vision:` 段）并与默认值深合并；缺失键取默认值
    pub fn from_yaml_str(s: &str) -> Result<Self, String> {
        let over: serde_yaml::Value = serde_yaml::from_str(s).map_err(e2s_yaml)?;
        let over_vision = match &over {
            serde_yaml::Value::Mapping(m) => m
                .get(serde_yaml::Value::String("vision".to_string()))
                .cloned()
                .unwrap_or(serde_yaml::Value::Null),
            _ => serde_yaml::Value::Null,
        };
        let mut base = serde_yaml::to_value(Self::default()).map_err(e2s_yaml)?;
        if !over_vision.is_null() {
            merge_yaml(&mut base, over_vision);
        }
        serde_yaml::from_value::<VisionConfig>(base).map_err(e2s_yaml)
    }
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let s = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        Self::from_yaml_str(&s)
    }
    pub fn load(path: &Path) -> Result<Self, String> {
        Self::from_file(path)
    }
}

fn e2s_yaml<E: std::fmt::Display>(e: E) -> String {
    format!("yaml: {e}")
}

fn merge_yaml(base: &mut serde_yaml::Value, over: serde_yaml::Value) {
    match (base, over) {
        (serde_yaml::Value::Mapping(b), serde_yaml::Value::Mapping(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(bv) => merge_yaml(bv, v),
                    None => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}
