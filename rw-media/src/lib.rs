//! rw-media：摄像头/文件采集 → 静止门控 → YOLOv8n 人形检测 → 触发确认 → JPEG 抓拍 → H.264 录像。
//!
//! 职责边界：
//! - 只做「采集 + 判定有人 + 抓拍 + 录像」；事件库/通知/守护由 rw-core / rw-agent 负责。
//! - 纯逻辑（门控、TriggerTracker、letterbox/decode/NMS、预录环、命名、配置）可离线单测；
//!   ffmpeg 编码与真实摄像头属集成验证项。
//! - 时间由调用方注入（帧 `ts_ms` / `LocalStamp`），便于离线测试。

pub mod capture;
pub mod detector;
pub mod gate;
pub mod record;
pub mod snapshot;

use std::path::Path;
use serde_yaml::Value;

use capture::CameraConfig;
use detector::DetectorConfig;
use gate::GateConfig;
use record::RecordConfig;
use snapshot::SnapshotConfig;

pub use capture::{Frame, FrameSource};
pub use detector::{Detection, TriggerTracker, YoloDetector};
pub use gate::{GateStats, MotionGate};
pub use record::{PreRollBuffer, RecordOutcome, Recorder};
pub use snapshot::{snapshot_path, video_path_for, LocalStamp};

/// 媒体链配置：沿用旧 `config.yaml` 的 camera/gate/detector/snapshot/record 段，缺省值对齐旧版。
#[derive(Debug, Clone)]
pub struct MediaConfig {
    pub camera: CameraConfig,
    pub gate: GateConfig,
    pub detector: DetectorConfig,
    pub snapshot: SnapshotConfig,
    pub record: RecordConfig,
}

fn field<'a>(root: &'a Value, section: &str, key: &str) -> Option<&'a Value> {
    root.get(section).and_then(|s| s.get(key))
}

fn g_u64(root: &Value, section: &str, key: &str, default: u64) -> u64 {
    field(root, section, key).and_then(|v| v.as_u64()).unwrap_or(default)
}

fn g_f64(root: &Value, section: &str, key: &str, default: f64) -> f64 {
    field(root, section, key)
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_u64().map(|x| x as f64))
                .or_else(|| v.as_i64().map(|x| x as f64))
        })
        .unwrap_or(default)
}

fn g_bool(root: &Value, section: &str, key: &str, default: bool) -> bool {
    field(root, section, key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn g_str(root: &Value, section: &str, key: &str) -> Option<String> {
    field(root, section, key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

impl MediaConfig {
    /// 从一段 YAML 文本解析；未出现的段/键用旧版默认值补齐，未知键忽略。
    pub fn from_yaml_str(text: &str) -> Result<Self, String> {
        let root: Value = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_yaml::from_str(text).map_err(|e| format!("解析 YAML 配置失败: {e}"))?
        };

        let camera = CameraConfig {
            index: g_u64(&root, "camera", "index", 0) as usize,
            source: g_str(&root, "camera", "source").filter(|s| !s.is_empty()),
            width: (g_u64(&root, "camera", "width", 1280) as usize).max(16),
            height: (g_u64(&root, "camera", "height", 720) as usize).max(16),
            fps: (g_u64(&root, "camera", "fps", 10) as usize).max(1),
            open_timeout_ms: g_u64(&root, "camera", "open_timeout_ms", 5000).max(100),
            read_timeout_ms: g_u64(&root, "camera", "read_timeout_ms", 5000).max(100),
        };
        let gate = GateConfig {
            enabled: g_bool(&root, "gate", "enabled", true),
            width: (g_u64(&root, "gate", "width", 160) as usize).max(32),
            diff_threshold: g_u64(&root, "gate", "diff_threshold", 12).min(255) as i32,
            min_changed_ratio: g_f64(&root, "gate", "min_changed_ratio", 0.004) as f32,
            force_every_seconds: g_f64(&root, "gate", "force_every_seconds", 3.0),
            idle_grace_seconds: g_f64(&root, "gate", "idle_grace_seconds", 4.0),
        };
        let detector = DetectorConfig {
            onnx_model: g_str(&root, "detector", "onnx_model")
                .unwrap_or_else(|| "models/yolov8n.onnx".into()),
            imgsz: (g_u64(&root, "detector", "imgsz", 640) as usize).max(32),
            conf: g_f64(&root, "detector", "conf", 0.55) as f32,
            iou: g_f64(&root, "detector", "iou", 0.45) as f32,
            threads: (g_u64(&root, "detector", "threads", 2) as usize).max(1),
            trigger_frames: (g_u64(&root, "detector", "trigger_frames", 3) as usize).max(1),
        };
        let snapshot = SnapshotConfig {
            dir: g_str(&root, "snapshot", "dir").unwrap_or_else(|| "data/captures".into()),
            jpeg_quality: (g_u64(&root, "snapshot", "jpeg_quality", 90) as u8).clamp(1, 100),
        };
        let record = RecordConfig {
            enabled: g_bool(&root, "record", "enabled", true),
            pre_roll_seconds: g_f64(&root, "record", "pre_roll_seconds", 8.0),
            pre_roll_jpeg_quality: (g_u64(&root, "record", "pre_roll_jpeg_quality", 80) as u8)
                .clamp(1, 100),
            pre_roll_max_bytes: (g_f64(&root, "record", "pre_roll_max_mb", 128.0).max(1.0)
                * 1024.0
                * 1024.0) as usize,
            max_seconds: g_f64(&root, "record", "max_seconds", 300.0),
            fps: camera.fps as f64,
            encoder: g_str(&root, "record", "ffmpeg_encoder").unwrap_or_else(|| "auto".into()),
            ffmpeg: crate::record::resolve_record_ffmpeg(
                &g_str(&root, "record", "ffmpeg").unwrap_or_else(|| "ffmpeg".into()),
            ),
            stop_timeout_seconds: g_f64(&root, "record", "join_timeout_seconds", 8.0).max(0.5),
            queue_size: (g_u64(&root, "record", "queue_size", 120) as usize).max(1),
        };

        Ok(Self { camera, gate, detector, snapshot, record })
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("读取配置失败 {}: {e}", path.display()))?;
        Self::from_yaml_str(&text)
    }
}

/// 从合并后的 AppConfig 透传段构造 MediaConfig（模型与 snapshot.dir 相对路径按 root 归一）。
pub fn media_config_from_app(app: &rw_core::AppConfig, root: &Path) -> Result<MediaConfig, String> {
    let mut map = serde_yaml::Mapping::new();
    let mut put = |name: &str, v: &Option<Value>| {
        if let Some(v) = v {
            map.insert(Value::String(name.to_string()), v.clone());
        }
    };
    put("camera", &app.camera);
    put("gate", &app.gate);
    put("detector", &app.detector);
    put("snapshot", &app.snapshot);
    put("record", &app.record);
    let text = serde_yaml::to_string(&Value::Mapping(map)).map_err(|e| format!("序列化媒体配置失败: {e}"))?;
    let mut media = MediaConfig::from_yaml_str(&text)?;
    media.detector.onnx_model = rw_core::paths::resolve_from(root, &media.detector.onnx_model).to_string_lossy().to_string();
    media.snapshot.dir = rw_core::paths::resolve_from(root, &media.snapshot.dir).to_string_lossy().to_string();
    Ok(media)
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self::from_yaml_str("{}").expect("默认配置必须可解析")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_match_legacy_values() {
        let cfg = MediaConfig::default();
        assert_eq!(cfg.camera.width, 1280);
        assert_eq!(cfg.camera.height, 720);
        assert_eq!(cfg.camera.fps, 10);
        assert_eq!(cfg.gate.width, 160);
        assert_eq!(cfg.gate.diff_threshold, 12);
        assert!((cfg.gate.min_changed_ratio - 0.004).abs() < 1e-6);
        assert!((cfg.gate.force_every_seconds - 3.0).abs() < 1e-9);
        assert_eq!(cfg.detector.imgsz, 640);
        assert!((cfg.detector.conf - 0.55).abs() < 1e-6);
        assert_eq!(cfg.detector.trigger_frames, 3);
        assert_eq!(cfg.snapshot.dir, "data/captures");
        assert_eq!(cfg.snapshot.jpeg_quality, 90);
        assert!((cfg.record.pre_roll_seconds - 8.0).abs() < 1e-9);
        assert!((cfg.record.max_seconds - 300.0).abs() < 1e-9);
        assert_eq!(cfg.record.encoder, "auto");
        assert_eq!(cfg.record.ffmpeg, "ffmpeg");
        assert_eq!(cfg.record.fps, 10.0);
    }

    #[test]
    fn config_yaml_overrides_sections() {
        let yaml = "camera:\n  fps: 5\n\
                    gate:\n  diff_threshold: 9\n  min_changed_ratio: 0.01\n\
                    detector:\n  conf: 0.4\n  trigger_frames: 5\n\
                    snapshot:\n  jpeg_quality: 75\n\
                    record:\n  pre_roll_seconds: 4\n  ffmpeg_encoder: libx264\n";
        let cfg = MediaConfig::from_yaml_str(yaml).unwrap();
        assert_eq!(cfg.camera.fps, 5);
        assert_eq!(cfg.gate.diff_threshold, 9);
        assert!((cfg.gate.min_changed_ratio - 0.01).abs() < 1e-6);
        assert!((cfg.detector.conf - 0.4).abs() < 1e-6);
        assert_eq!(cfg.detector.trigger_frames, 5);
        assert_eq!(cfg.snapshot.jpeg_quality, 75);
        assert!((cfg.record.pre_roll_seconds - 4.0).abs() < 1e-9);
        assert_eq!(cfg.record.encoder, "libx264");
        assert_eq!(cfg.record.fps, 5.0);
    }

    #[test]
    fn config_load_missing_file_returns_error() {
        let p = std::env::temp_dir().join("rw_media_definitely_missing_config_12345.yaml");
        let err = MediaConfig::load(&p).unwrap_err();
        assert!(err.contains("读取配置失败"), "{err}");
    }

    #[test]
    fn media_config_from_app_matches_sections_and_root() {
        let mut app = rw_core::AppConfig::default();
        app.camera = Some(serde_yaml::from_str("source: 'rtsp://127.0.0.1:8554/cam'\nwidth: 640\nheight: 360\nfps: 8\nopen_timeout_ms: 7000\n").unwrap());
        app.detector = Some(serde_yaml::from_str("onnx_model: custom/y.onnx\ntrigger_frames: 4\n").unwrap());
        app.snapshot = Some(serde_yaml::from_str("dir: shots\njpeg_quality: 80\n").unwrap());
        let m = media_config_from_app(&app, Path::new("D:/data-root")).unwrap();
        assert_eq!(m.camera.source.as_deref(), Some("rtsp://127.0.0.1:8554/cam"));
        assert_eq!((m.camera.width, m.camera.height, m.camera.fps), (640, 360, 8));
        assert_eq!(m.camera.open_timeout_ms, 7000);
        assert_eq!(m.detector.trigger_frames, 4);
        assert_eq!(m.snapshot.jpeg_quality, 80);
        assert!(m.detector.onnx_model.replace('\\', "/").ends_with("data-root/custom/y.onnx"), "{}", m.detector.onnx_model);
        assert!(m.snapshot.dir.replace('\\', "/").ends_with("data-root/shots"), "{}", m.snapshot.dir);
    }
}
