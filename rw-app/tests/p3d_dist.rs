// P3d 集成测试：默认数据根 / 首次运行自动生成 config.yaml / 模板可解析且路径相对 root
use std::fs;
use std::path::{Path, PathBuf};

use rw_app::{ensure_default_config, resolve_root_from, DEFAULT_CONFIG_YAML};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rw-app-p3d-{tag}-{}-{}",
        std::process::id(),
        rw_app::now_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn default_config_template_parses_and_resolves_relative_to_root() {
    let root = temp_dir("cfg");
    let cfg_path = root.join("config.yaml");
    fs::write(&cfg_path, DEFAULT_CONFIG_YAML).unwrap();
    let cfg = rw_core::load_config_with_root(&cfg_path, Some(&root)).expect("default template must parse");

    let root_slash = root.to_string_lossy().replace('\\', "/").to_lowercase();
    let expect = |rel: &str| format!("{root_slash}/{rel}");
    let norm = |s: &str| s.replace('\\', "/").to_lowercase();

    // 模型路径：相对 root 解析到 <root>/models/*.onnx
    assert_eq!(norm(&cfg.vision.models.det), expect("models/det_10g.onnx"));
    assert_eq!(norm(&cfg.vision.models.rec), expect("models/w600k_r50.onnx"));
    assert_eq!(norm(&cfg.vision.models.lite_det), expect("models/det_500m.onnx"));
    assert_eq!(norm(&cfg.vision.models.lite_rec), expect("models/w600k_mbf.onnx"));

    // vision 段完整（含 perf 默认）
    assert_eq!(cfg.vision.models.tier, "auto");
    assert_eq!(cfg.vision.perf.intra_threads, 0);
    assert!(!cfg.vision.perf.spin);
    assert!(!cfg.vision.perf.parallel_execution);
    assert!((cfg.vision.thresholds.high - 0.42).abs() < 1e-6);
    assert_eq!(cfg.vision.stranger.prompt_after_hits, 3);

    // 透传段：detector.onnx_model 指向 root/models/yolov8n.onnx
    let det_model = cfg
        .detector
        .as_ref()
        .and_then(|d| d.get("onnx_model"))
        .and_then(|v| v.as_str())
        .expect("detector.onnx_model must exist");
    assert_eq!(norm(det_model), expect("models/yolov8n.onnx"));

    // record 段：ffmpeg 保持裸命令名（由运行期同目录查找）；record.audio 段已确认无消费方，
    // T10A 起从默认模板移除（见 tests/config_leaf_keys_contract.rs DEAD_KEYS），不再断言。
    let rec = cfg.record.as_ref().expect("record section");
    assert_eq!(rec.get("ffmpeg").and_then(|v| v.as_str()), Some("ffmpeg"));
    assert!(rec.get("audio").is_none(), "record.audio 死键不得回归默认模板");

    // 关键默认值（与界面设置页读取一致）
    assert_eq!(cfg.camera.as_ref().and_then(|c| c.get("index")).and_then(|v| v.as_u64()), Some(0));
    assert_eq!(cfg.snapshot.as_ref().and_then(|s| s.get("keep_days")).and_then(|v| v.as_u64()), Some(30));
    assert_eq!(cfg.voice.as_ref().and_then(|s| s.get("cooldown_seconds")).and_then(|v| v.as_u64()), Some(60));
    assert_eq!(cfg.voice.as_ref().and_then(|s| s.get("volume_mode")).and_then(|v| v.as_str()), Some("off"));
    assert_eq!(cfg.heartbeat.as_ref().and_then(|s| s.get("interval_minutes")).and_then(|v| v.as_u64()), Some(30));
    assert!((cfg.storage.max_total_gb - 20.0).abs() < 1e-6);
    assert_eq!(norm(&cfg.storage.database), expect("var/db/events.db"));
    assert_eq!(norm(&cfg.outbox.database), expect("var/db/outbox.db"));
    assert_eq!(norm(&cfg.outbox.media_dir), expect("var/outbox"));
    assert_eq!(cfg.notify.channel, "wecom_bot");
    assert_eq!(cfg.notify.wecom_bot.webhook, "");
    assert_eq!(norm(cfg.snapshot.as_ref().and_then(|s| s.get("dir")).and_then(|v| v.as_str()).unwrap()), expect("data/captures"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn ensure_default_config_creates_once_and_never_overwrites() {
    let root = temp_dir("ensure");
    let cfg_path = root.join("config.yaml");
    assert!(ensure_default_config(&root).unwrap());
    assert!(cfg_path.is_file());
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), DEFAULT_CONFIG_YAML);

    // 已存在时不覆盖
    fs::write(&cfg_path, "camera:\n  index: 1\n").unwrap();
    assert!(!ensure_default_config(&root).unwrap());
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), "camera:\n  index: 1\n");

    // 新建的 root 上级可自动创建目录
    let nested = root.join("fresh/extract");
    assert!(ensure_default_config(&nested).unwrap());
    assert!(nested.join("config.yaml").is_file());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resolve_root_prefers_arg_env_then_exe_dir() {
    let exe = Path::new("D:/dist/room-watch-0.1.0-win-x64/rw-app.exe");

    let args = vec!["rw-app.exe".to_string(), "--root".to_string(), "D:/custom".to_string()];
    assert_eq!(resolve_root_from(&args, Some("D:/env"), Some(exe)).unwrap(), PathBuf::from("D:/custom"));

    let args = vec!["rw-app.exe".to_string(), "--root=D:/eq".to_string()];
    assert_eq!(resolve_root_from(&args, Some("D:/env"), Some(exe)).unwrap(), PathBuf::from("D:/eq"));

    let args = vec!["rw-app.exe".to_string()];
    assert_eq!(resolve_root_from(&args, Some("D:/env"), Some(exe)).unwrap(), PathBuf::from("D:/env"));

    // 无参数/环境变量 → exe 所在目录（不是 cwd）
    assert_eq!(
        resolve_root_from(&args, None, Some(exe)).unwrap(),
        PathBuf::from("D:/dist/room-watch-0.1.0-win-x64")
    );
    // 空值忽略
    assert_eq!(
        resolve_root_from(&args, Some("   "), Some(exe)).unwrap(),
        PathBuf::from("D:/dist/room-watch-0.1.0-win-x64")
    );
    // 极端：都缺失返回 None
    assert_eq!(resolve_root_from(&args, None, None), None);
}
