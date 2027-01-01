//! T10A 契约测试：`rw-app/default-config.yaml` 模板叶子键归属契约。
//!
//! 规则：
//! 1. 模板中出现的每一个叶子键（dotted path）必须 ∈ `EXPECTED_LEAVES` 白名单
//!    （白名单逐键注明消费方 crate/模块；未来新增配置键必须同步白名单，否则本测试失败——这正是目的）；
//! 2. 白名单中的每一个键也必须仍出现在模板中（防止白名单与模板漂移）；
//! 3. 曾经清理过的死键（`DEAD_KEYS`，零消费、已从模板删除）不得回归复活。
//!
//! 解析用 `include_str!(concat!(env!("CARGO_MANIFEST_DIR"), ...))`，不依赖测试 CWD。

use std::collections::BTreeSet;

use serde_yaml::Value;

const TEMPLATE: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/default-config.yaml"));

/// 从 YAML 树收集全部叶子键（dotted path）。映射递归；序列与标量（含 null）视为叶子。
fn collect_leaves(prefix: &str, value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Mapping(map) => {
            for (k, v) in map {
                let key = k.as_str().unwrap_or_default().to_string();
                let path = if prefix.is_empty() { key } else { format!("{prefix}.{key}") };
                collect_leaves(&path, v, out);
            }
        }
        _ => {
            out.insert(prefix.to_string());
        }
    }
}

/// 模板叶子键白名单。每行注明真实消费方（T10A 逐键 grep 核对）。
const EXPECTED_LEAVES: &[&str] = &[
    // ── camera（消费：rw-media/src/lib.rs CameraConfig + rw-agent/watcher.rs 采集来源解析，T3 RTSP/本地文件）
    "camera.index",
    "camera.source",
    "camera.width",
    "camera.height",
    "camera.fps",
    "camera.open_timeout_ms",
    "camera.read_timeout_ms",
    "camera.reconnect_seconds",
    "camera.reconnect_max_seconds",
    // ── gate（消费：rw-media/src/lib.rs GateConfig，帧间差分门）
    "gate.enabled",
    "gate.width",
    "gate.diff_threshold",
    "gate.min_changed_ratio",
    "gate.force_every_seconds",
    "gate.idle_grace_seconds",
    // ── detector（消费：rw-media/src/lib.rs DetectorConfig + rw-agent/watcher.rs cooldown）
    "detector.onnx_model",
    "detector.threads",
    "detector.conf",
    "detector.iou",
    "detector.imgsz",
    "detector.trigger_frames",
    "detector.cooldown_seconds",
    // ── snapshot（消费：rw-media/src/lib.rs SnapshotConfig + rw-core/retention.rs keep_days）
    "snapshot.dir",
    "snapshot.keep_days",
    "snapshot.jpeg_quality",
    // ── record（消费：rw-media/src/lib.rs RecordConfig + rw-agent/watcher.rs idle_stop_seconds）
    "record.enabled",
    "record.pre_roll_seconds",
    "record.pre_roll_jpeg_quality",
    "record.pre_roll_max_mb",
    "record.idle_stop_seconds",
    "record.max_seconds",
    "record.queue_size",
    "record.ffmpeg",
    "record.ffmpeg_encoder",
    "record.join_timeout_seconds",
    // ── heartbeat（消费：rw-aux/src/heartbeat.rs interval_minutes；stale_after_seconds 为
    //    rw-agent/watcher.rs 兜底（health.stale_after_seconds 优先））
    "heartbeat.interval_minutes",
    "heartbeat.stale_after_seconds",
    // ── monitor（消费：rw-aux/src/heartbeat.rs HeartbeatConfig::from_app_config；URL 留空=显式关闭。
    //    fail_url/start_url 仅解析进配置，当前不发送（无消费逻辑））
    "monitor.heartbeat_url",
    "monitor.heartbeat_fail_url",
    "monitor.heartbeat_start_url",
    "monitor.heartbeat_timeout_seconds",
    // ── storage（消费：rw-core/src/retention.rs RetentionConfig；database/status 路径由代码固定）
    "storage.max_total_gb",
    "storage.min_free_gb",
    "storage.check_minutes",
    "storage.protect_seconds",
    "storage.warn_days",
    // ── outbox（消费：rw-core/src/paths.rs outbox_database + Outbox::open）
    "outbox.database",
    "outbox.media_dir",
    // ── guardian（消费：rw-agent/src/guardian.rs stall_confirmations + watcher.rs max_backoff_seconds）
    "guardian.stall_confirmations",
    "guardian.max_backoff_seconds",
    // ── health（模板不含任何键；watcher.rs 的 stale_after_seconds 兜底自 heartbeat.stale_after_seconds）
    // ── notify（消费：rw-core/src/config.rs NotifyConfig + notify/mod.rs + rw-agent/pipeline.rs T2 events 过滤）
    "notify.channel",
    "notify.title",
    "notify.channels",
    "notify.wxpusher.app_token",
    "notify.wxpusher.uid",
    "notify.wxpusher.events",
    "notify.serverchan.sendkey",
    "notify.serverchan.events",
    "notify.wecom_bot.webhook",
    "notify.wecom_bot.send_video",
    "notify.wecom_bot.events",
    "notify.wecom_bot.video.max_mb",
    "notify.wecom_bot.video.width",
    "notify.wecom_bot.video.fps",
    "notify.wecom_bot.video.audio",
    "notify.webhook.url",
    "notify.webhook.timeout_seconds",
    "notify.webhook.max_image_mb",
    "notify.webhook.events",
    // ── voice（消费：rw-aux/src/voice.rs VoiceConfig + rw-agent/voice_rules/policy 语音选择器）
    //     volume_mode / ensure_system_volume / restore_system_volume 被解析但当前不生效
    //     （effective_volume_mode 恒 "off"、touches_system_volume 恒 false，见 rw-aux/voice.rs 头注释）。
    "voice.enabled",
    "voice.text",
    "voice.require_face",
    "voice.cooldown_seconds",
    "voice.volume",
    "voice.rate",
    "voice.voice_contains",
    "voice.preprocess",
    "voice.cache_dir",
    "voice.volume_mode",
    "voice.ensure_system_volume",
    "voice.restore_system_volume",
    // ── update（消费：rw-app/src/lib.rs auto_update_check_enabled 读 update.enabled，默认 false；
    //    sha256 校验为代码强制；仓库/间隔等硬编码于 rw-app/src/updater.rs）
    "update.enabled",
    // ── vision（消费：rw-vision/src/config.rs VisionConfig 强类型段）
    "vision.models.det",
    "vision.models.rec",
    "vision.models.lite_det",
    "vision.models.lite_rec",
    "vision.models.tier",
    "vision.detect.score_thresh",
    "vision.detect.nms_iou",
    "vision.detect.input_size",
    "vision.low_light.enabled",
    "vision.low_light.target_luma",
    "vision.low_light.clahe_clip",
    "vision.low_light.max_gain",
    "vision.low_light.denoise",
    "vision.low_light.sharpen",
    "vision.quality.min_det",
    "vision.quality.min_face_px",
    "vision.quality.min_blur",
    "vision.quality.luma",
    "vision.quality.yaw",
    "vision.quality.pitch",
    "vision.thresholds.high",
    "vision.thresholds.low",
    "vision.thresholds.cluster",
    "vision.multi_frame.window_ms",
    "vision.multi_frame.top_k",
    "vision.stranger.prompt_after_hits",
    "vision.stranger.hit_dedup_seconds",
    "vision.perf.intra_threads",
    "vision.perf.det_intra_threads",
    "vision.perf.rec_intra_threads",
    "vision.perf.inter_threads",
    "vision.perf.spin",
    "vision.perf.parallel_execution",
    "vision.perf.prepare_threads",
];

/// 已清理死键（T10A 逐键 grep 全部 crate 确认零消费后删除）。禁止回归模板。
const DEAD_KEYS: &[&str] = &[
    "camera.backend",
    "detector.engine",
    "detector.model",
    "detector.capture_window",
    "record.owner_at_computer",
    "record.min_seconds",
    "record.max_total_seconds",
    "record.codec",
    "record.draw_boxes",
    "record.audio.enabled",
    "record.audio.device",
    "record.audio.samplerate",
    "record.audio.channels",
    "record.audio.keep_wav",
    "record.audio.ffmpeg",
    "record.audio.merge_timeout_seconds",
    "snapshot.draw_boxes",
    "behavior.skip_when_user_active",
    "behavior.idle_threshold_seconds",
    "monitor.heartbeat_interval_seconds",
    "storage.database",
    "storage.status",
    "outbox.max_age_days",
    "outbox.max_total_mb",
    "gallery.host",
    "gallery.port",
    "gallery.token",
    "update.repo",
    "update.channel",
    "update.check_interval_hours",
    "update.allow_minor",
    "update.allow_downgrade",
    "update.require_checksum",
    "voice.loudness.target_peak_dbfs",
    "voice.loudness.ceiling_dbfs",
    "voice.loudness.trim",
    "voice.loudness.highpass_hz",
    "voice.loudness.compress",
    "voice.loudness.threshold_dbfs",
    "voice.loudness.ratio",
    "voice.loudness.lookahead_ms",
    "voice.loudness.smooth_ms",
    "guardian.check_seconds",
    "guardian.stale_seconds",
    "guardian.watcher_log",
    "guardian.state",
    "guardian.lock",
    "guardian.history",
    "guardian.desired_state",
    "health.path",
    "health.exit_record",
    "health.fault_log",
    "health.snapshot_seconds",
    "health.stall_seconds",
];

fn template_leaves() -> BTreeSet<String> {
    let root: Value = serde_yaml::from_str(TEMPLATE).expect("default-config.yaml 必须可解析");
    let mut out = BTreeSet::new();
    collect_leaves("", &root, &mut out);
    out
}

#[test]
fn every_template_leaf_key_has_a_whitelisted_consumer() {
    let leaves = template_leaves();
    let whitelist: BTreeSet<&str> = EXPECTED_LEAVES.iter().copied().collect();
    let unknown: Vec<&String> = leaves.iter().filter(|k| !whitelist.contains(k.as_str())).collect();
    assert!(
        unknown.is_empty(),
        "模板出现白名单之外的叶子键（新增配置键必须同步 EXPECTED_LEAVES 白名单并注明消费方）：{unknown:?}"
    );
}

#[test]
fn whitelist_matches_template_exactly_no_drift() {
    let leaves = template_leaves();
    let whitelist: BTreeSet<&str> = EXPECTED_LEAVES.iter().copied().collect();
    let missing_in_template: Vec<&&str> = whitelist.iter().filter(|k| !leaves.contains(**k)).collect();
    assert!(
        missing_in_template.is_empty(),
        "白名单中的键已不在模板里（请同步清理白名单）：{missing_in_template:?}"
    );
}

#[test]
fn cleaned_dead_keys_never_come_back() {
    let leaves = template_leaves();
    let revived: Vec<&&str> = DEAD_KEYS.iter().filter(|k| leaves.contains(**k)).collect();
    assert!(
        revived.is_empty(),
        "以下死键曾确认零消费并从模板删除，不得回归：{revived:?}"
    );
}
