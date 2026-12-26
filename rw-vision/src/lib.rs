//! rw-vision：低光增强 → 质量门控 → SCRFD 检测 → ArcFace 512 维 → 双阈值匹配 → 陌生人聚类
pub mod align;
pub mod cluster;
pub mod config;
pub mod detect;
pub mod embed;
pub mod matcher;
pub mod prepare;
pub mod quality;

pub use align::{align_face, similarity_params, AlignedFace, ARCFACE_TEMPLATE};
pub use cluster::{ClusterConfig, ClusterInfo, ClusterUpdate, EmbeddingRecord, ObserveMeta, StrangerIndex};
pub use config::*;
pub use detect::ScrfdDetector;
pub use embed::ArcFaceEmbedder;
pub use matcher::{decide, Decision, Embedding, MultiFrameAggregator, PersonKind, Template, TemplateStore, EMBED_DIM};
pub use prepare::{enhance_low_light, gamma_adjust, mean_luma};
pub use quality::{assess, estimate_pose, laplacian_variance, FaceHit, QualityReport};

use std::path::Path;
use image::RgbImage;
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;

#[derive(Debug, Clone)]
pub struct FaceAnalysis {
    pub hit: FaceHit,
    pub quality: QualityReport,
    pub embedding: Embedding,
    pub alt_embedding: Option<Embedding>,
    pub aligned: AlignedFace,
}

pub struct AnalyzeOutcome {
    pub enhanced: RgbImage,
    pub analysis: Option<FaceAnalysis>,
    pub rejects: Vec<QualityReport>,
}

/// 后端替换口：未来换许可更宽松的模型或其它推理后端时，上层不动
pub trait VisionBackend {
    fn detect(&mut self, roi: &RgbImage) -> Result<Vec<FaceHit>, String>;
    fn embed(&mut self, aligned: &AlignedFace) -> Result<Embedding, String>;
}

pub struct OnnxVision {
    pub detector: ScrfdDetector,
    pub embedder: ArcFaceEmbedder,
    pub tier: String,
    /// 实际加载的检测/识别模型文件名（供 bench 报告与排障）
    pub det_model: String,
    pub rec_model: String,
    _env: Environment,
}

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

/// 初始化 ONNX Runtime 环境：优先 ORT_DYLIB_PATH，其次 exe 同目录的 onnxruntime.dll，
/// 否则按默认搜索（PATH / 系统默认 DLL 搜索）。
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
    builder.with_name("rw-vision").build().map_err(e2s)
}

/// 逻辑核数（auto 档位与 ORT 默认线程数用）
pub fn logical_cores() -> usize {
    std::thread::available_parallelism().map(|v| v.get()).unwrap_or(1)
}

/// `tier: auto` 的明确规则：
/// - 逻辑核数 ≥ 8 → `full`（det_10g + w600k_r50）；否则 → `lite`（det_500m + w600k_mbf）
/// - 显式 `full` / `lite`（含 CLI `--tier`）优先；未知取值回退 `full`（与旧行为一致）
pub fn resolve_tier(cfg: &VisionConfig, tier_override: Option<&str>, cores: usize) -> String {
    let t = tier_override.unwrap_or(cfg.models.tier.as_str()).trim().to_ascii_lowercase();
    match t.as_str() {
        "lite" => "lite".into(),
        "full" => "full".into(),
        "auto" => {
            if cores >= 8 {
                "full".into()
            } else {
                "lite".into()
            }
        }
        _ => "full".into(),
    }
}

/// ORT intra-op 线程数：显式配置优先；自动 = 逻辑核数，上限 16（避免超订）
pub fn resolve_intra_threads(perf: &PerfConfig) -> usize {
    if perf.intra_threads > 0 {
        perf.intra_threads
    } else {
        logical_cores().clamp(1, 16)
    }
}

/// 检测器 intra-op 线程数：det_intra_threads 优先，否则跟随 resolve_intra_threads
pub fn resolve_det_intra_threads(perf: &PerfConfig) -> usize {
    if perf.det_intra_threads > 0 {
        perf.det_intra_threads
    } else {
        resolve_intra_threads(perf)
    }
}

/// 识别器 intra-op 线程数：rec_intra_threads 优先，否则跟随 resolve_intra_threads
pub fn resolve_rec_intra_threads(perf: &PerfConfig) -> usize {
    if perf.rec_intra_threads > 0 {
        perf.rec_intra_threads
    } else {
        resolve_intra_threads(perf)
    }
}

/// ORT inter-op 线程数：顺序执行模式下恒为 1
pub fn resolve_inter_threads(perf: &PerfConfig) -> usize {
    if perf.inter_threads > 0 {
        perf.inter_threads
    } else {
        1
    }
}

/// 按档位展开 0=自动 的线程默认值（不改配置文件；load 与 bench 报告共用同一份展开结果）
/// - full：intra/rec = min(逻辑核, 16)
/// - lite：小模型并行收益低、同步开销占比高 → intra=min(逻辑核, 8)、rec=min(逻辑核, 6)
pub fn effective_perf(perf: &PerfConfig, tier: &str) -> PerfConfig {
    let cores = logical_cores().max(1);
    let mut p = perf.clone();
    let lite = tier == "lite";
    if p.intra_threads == 0 {
        p.intra_threads = if lite { cores.min(8) } else { cores.min(16) };
    }
    if p.det_intra_threads == 0 {
        p.det_intra_threads = p.intra_threads;
    }
    if p.rec_intra_threads == 0 {
        p.rec_intra_threads = if lite { cores.min(6).min(p.intra_threads) } else { p.intra_threads };
    }
    if p.inter_threads == 0 {
        p.inter_threads = 1;
    }
    if p.prepare_threads == 0 {
        p.prepare_threads = cores.min(8);
    }
    p
}

/// 统一的 ORT 会话构建：显式全量图优化 + 线程数 + 执行模式 + 是否自旋
pub(crate) fn build_session(
    env: &Environment,
    model: &Path,
    perf: &PerfConfig,
    intra_threads: usize,
) -> Result<Session, String> {
    let mut builder = Session::builder(env)
        .map_err(e2s)?
        .with_optimization_level(GraphOptimizationLevel::All)
        .map_err(e2s)?
        .with_intra_threads(intra_threads)
        .map_err(e2s)?
        .with_inter_threads(resolve_inter_threads(perf))
        .map_err(e2s)?
        .with_parallel_execution(perf.parallel_execution)
        .map_err(e2s)?
        .with_intra_op_spinning(perf.spin)
        .map_err(e2s)?
        .with_inter_op_spinning(perf.spin)
        .map_err(e2s)?;
    builder
        .commit_from_file(model)
        .map_err(|e| format!("load {}: {e}", model.display()))
}

fn init_prepare_pool(cfg: &VisionConfig) {
    // 显式配置优先；自动 = 逻辑核数上限 8（与实测最优一致，避免 20 线程在大小核上超订）
    let n = if cfg.perf.prepare_threads > 0 {
        cfg.perf.prepare_threads
    } else {
        logical_cores().clamp(1, 8)
    };
    // 全局池只能初始化一次；失败（已初始化）忽略，沿用现有池
    let _ = rayon::ThreadPoolBuilder::new().num_threads(n).build_global();
}

fn file_name_of(p: &str) -> Result<String, String> {
    Path::new(p)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("invalid model path: {p}"))
}

impl OnnxVision {
    pub fn load_with_env(
        env: Environment,
        cfg: &VisionConfig,
        models_dir: &Path,
        tier_override: Option<&str>,
    ) -> Result<Self, String> {
        Self::load_with_env_and_models(env, cfg, models_dir, tier_override, None, None)
    }

    /// 允许单独覆盖检测/识别模型文件名（如组合档「det_500m + w600k_r50」对比用）
    pub fn load_with_env_and_models(
        env: Environment,
        cfg: &VisionConfig,
        models_dir: &Path,
        tier_override: Option<&str>,
        det_override: Option<&str>,
        rec_override: Option<&str>,
    ) -> Result<Self, String> {
        init_prepare_pool(cfg);
        let tier = resolve_tier(cfg, tier_override, logical_cores());
        let lite = tier == "lite";
        let perf = effective_perf(&cfg.perf, &tier);
        let det_default: &str = if lite { &cfg.models.lite_det } else { &cfg.models.det };
        let rec_default: &str = if lite { &cfg.models.lite_rec } else { &cfg.models.rec };
        let det_name = file_name_of(det_override.unwrap_or(det_default))?;
        let rec_name = file_name_of(rec_override.unwrap_or(rec_default))?;
        let det_path = models_dir.join(&det_name);
        let rec_path = models_dir.join(&rec_name);
        let detector = ScrfdDetector::load(
            &env,
            &det_path,
            cfg.detect.input_size,
            cfg.detect.score_thresh,
            cfg.detect.nms_iou,
            &perf,
        )?;
        let embedder = ArcFaceEmbedder::load(&env, &rec_path, &perf)?;
        Ok(Self {
            detector,
            embedder,
            tier,
            det_model: det_name,
            rec_model: rec_name,
            _env: env,
        })
    }

    pub fn load(cfg: &VisionConfig, models_dir: &Path, tier_override: Option<&str>) -> Result<Self, String> {
        let env = init_environment()?;
        Self::load_with_env(env, cfg, models_dir, tier_override)
    }

    pub fn load_with_models(
        cfg: &VisionConfig,
        models_dir: &Path,
        tier_override: Option<&str>,
        det_override: Option<&str>,
        rec_override: Option<&str>,
    ) -> Result<Self, String> {
        let env = init_environment()?;
        Self::load_with_env_and_models(env, cfg, models_dir, tier_override, det_override, rec_override)
    }

    /// ROI 全链路：增强 → 检测 → 质量门控 → 对齐 → embedding（增强前后各一版取高分）
    pub fn analyze_roi(&mut self, roi: &RgbImage, cfg: &VisionConfig) -> Result<AnalyzeOutcome, String> {
        let enhanced = enhance_low_light(roi, &cfg.low_light);
        let hits = self.detector.detect(&enhanced)?;
        let enhanced_changed = enhanced.as_raw() != roi.as_raw();
        let mut rejects: Vec<QualityReport> = Vec::new();
        let mut analysis: Option<FaceAnalysis> = None;
        for hit in hits {
            let report = assess(roi, &enhanced, &hit, &cfg.quality);
            if !report.passed {
                rejects.push(report);
                continue;
            }
            let Some(aligned) = align_face(&enhanced, &hit.landmarks) else {
                continue;
            };
            let embedding = self.embedder.embed(&aligned)?;
            let alt_embedding = if enhanced_changed {
                align_face(roi, &hit.landmarks).and_then(|a| self.embedder.embed(&a).ok())
            } else {
                None
            };
            analysis = Some(FaceAnalysis { hit, quality: report, embedding, alt_embedding, aligned });
            break;
        }
        Ok(AnalyzeOutcome { enhanced, analysis, rejects })
    }

    pub fn analyze_image(&mut self, path: &Path, cfg: &VisionConfig) -> Result<AnalyzeOutcome, String> {
        let img = image::open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))?
            .to_rgb8();
        self.analyze_roi(&img, cfg)
    }
}

impl VisionBackend for OnnxVision {
    fn detect(&mut self, roi: &RgbImage) -> Result<Vec<FaceHit>, String> {
        self.detector.detect(roi)
    }
    fn embed(&mut self, aligned: &AlignedFace) -> Result<Embedding, String> {
        self.embedder.embed(aligned)
    }
}
