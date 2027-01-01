//! T6 自定义路径同进程端到端闭环：真实 Pipeline::handle_trigger 写库与 JPEG，AppState/storage_ops 直接读取同一事件。
//! 不加载 ONNX 模型、不接摄像头、不访问网络、不修改全局环境变量、不拉起任何外部测试进程。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rw_agent::pipeline::{FaceObservation, FrameRecognizer, Pipeline, TriggerInput};
use rw_app::storage_ops::list_events_filtered_impl;
use rw_app::{list_captures_impl, AppState};
use rw_core::load_config_with_root;
use rw_media::snapshot::LocalStamp;
use rw_media::{Detection, Frame};

struct NullFaceRecognizer;

impl FrameRecognizer for NullFaceRecognizer {
    fn analyze(&mut self, _frame: &Frame, _det: Option<&Detection>) -> Result<Option<FaceObservation>, String> {
        Ok(None)
    }
}

struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_temp_root() -> TempRoot {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let base = std::env::var_os("RW_TMP_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let root = base.join(format!(
        "rw_app_t6_e2e_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).expect("创建测试临时 root");
    TempRoot(root)
}

#[test]
fn custom_paths_same_process_pipeline_write_appstate_read_closed_loop() {
    let tmp = make_temp_root();
    let root: &Path = &tmp.0;
    // a) 自定义相对 snapshot.dir 与 outbox.database（按 root 解析），无模型/外网依赖
    fs::write(
        root.join("config.yaml"),
        "snapshot:
  dir: custom_shots
outbox:
  database: var/db/custom_events.db
",
    )
    .unwrap();
    fs::write(root.join("config.local.yaml"), "notify:
  send_video: false
").unwrap();

    let cfg = load_config_with_root(&root.join("config.yaml"), Some(root)).expect("加载测试配置");
    // Pipeline::open 仅打开 SQLite outbox/vision 与模板文件，不加载任何 ONNX 模型；识别器注入返回 Ok(None) 的无脸实现
    let mut pipeline = Pipeline::open(root, &cfg, false, Box::new(NullFaceRecognizer))
        .expect("Pipeline::open 自定义路径 root");

    // b) 真实走 handle_trigger 写出 JPEG 与 events 行（无脸 alert 默认策略产生 stranger_enter）
    let ts_ms = 1_700_000_123_456i64;
    let frame = Frame {
        rgb: vec![48u8; 32 * 32 * 3],
        width: 32,
        height: 32,
        ts_ms: ts_ms as u64,
    };
    let outcome = pipeline
        .handle_trigger(
            TriggerInput {
                ts_ms,
                frame,
                detections: Vec::new(),
                stamp: LocalStamp::now(),
            },
            None,
        )
        .expect("handle_trigger 写入事件与抓拍");

    let custom_cap = root.join("custom_shots");
    assert!(outcome.jpg_path.starts_with(&custom_cap), "JPEG 必须写入自定义目录: {:?}", outcome.jpg_path);
    assert!(outcome.jpg_path.is_file(), "JPEG 文件真实存在");
    assert!(fs::metadata(&outcome.jpg_path).unwrap().len() > 0, "JPEG 文件非空");
    assert_eq!(outcome.kind, "stranger_enter", "无脸 alert 默认策略应为陌生人事件");
    let custom_db = root.join("var/db/custom_events.db");
    assert!(custom_db.is_file(), "事件确实写入自定义 outbox.database");
    assert!(!root.join("var/db/outbox.db").exists(), "默认 outbox.db 未被误建");
    assert!(!root.join("data/captures").exists(), "默认 captures 目录未被误写");

    // c) 同一 root 直接以 AppState / storage_ops / list_captures_impl 读取，验证读到同一个事件与同一张 JPEG
    let st = AppState::new(root.to_path_buf());
    assert_eq!(st.captures_dir(), custom_cap);
    assert_eq!(st.outbox_db(), custom_db);

    let rows = list_events_filtered_impl(&st, 50, 0, None).expect("查询自定义库事件列表");
    assert_eq!(rows.len(), 1, "自定义事件库恰有刚写入的 1 条事件");
    assert_eq!(rows[0].id, outcome.event_id, "AppState 读到的事件 id 与 handle_trigger 返回一致");
    assert_eq!(rows[0].kind, outcome.kind);
    let expected_jpg_norm = outcome.jpg_path.to_string_lossy().replace('\\', "/");
    assert_eq!(st.safe_media(&outcome.jpg_path.to_string_lossy()), Some(expected_jpg_norm.clone()), "自定义目录 JPEG 通过 safe_media 白名单");
    assert_eq!(rows[0].snapshot_path.as_deref(), Some(expected_jpg_norm.as_str()), "事件 snapshot_path 就是刚写入的 JPEG");

    let caps = list_captures_impl(&st, 10).unwrap();
    assert_eq!(caps.len(), 1, "相册/抓拍列表扫到自定义目录");
    assert_eq!(caps[0].items.len(), 1);
    assert_eq!(caps[0].items[0].jpg, expected_jpg_norm, "相册返回同一张 JPEG");
    assert_eq!(caps[0].items[0].bytes, fs::metadata(&outcome.jpg_path).unwrap().len(), "相册读取 JPEG 大小一致");
}
