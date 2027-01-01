# rw-core

room-watch Rust 重写的监控主干（P2a）：配置深合并与路径归一、事件 + SQLite outbox、通知渠道（4 渠道）、陌生人第 3 次提醒拼装、CLI。全程离线可测，不依赖摄像头/模型。

## 构建 / 测试（Windows · 本机）

```
export PATH="/d/Rust/cargo/bin:/d/Rust/mingw64/bin:$PATH"
export RUSTUP_HOME='D:\Rust\rustup' CARGO_HOME='D:\Rust\cargo'
export ORT_DYLIB_PATH='D:\Rust\onnxruntime\onnxruntime.dll'
cd "C:/Users/Alec/Documents/WorkBuddy Data/room-watch开发/rw"
cargo test -p rw-core
cargo build --release -p rw-core
```

（必须在 `rw/` 目录内跑 cargo，`.cargo/config.toml` 已把 target-dir 指到纯 ASCII 路径。）

## 模块

| 文件 | 职责 |
|---|---|
| `src/config.rs` | `AppConfig`：`vision`(rw-vision `VisionConfig`) / `notify` / `outbox` / `monitor` / `storage` / `gallery` 强类型（gallery 段已无功能消费方，仅保留结构兼容）；其余段以 `serde_yaml::Value` 透传（无错解析、容忍未知键）。`merge_yaml` 深合并、`normalize_paths_yaml` 路径归一（纯函数）、`load_config(_with_root)`、`set_local_value`（写前 `validate_merged_doc` schema 校验，失败不落盘）、`merged_effective_doc`（`config show` 用，保留 `ui` 等强类型之外的段） |
| `src/paths.rs` | `DataPaths{root}`：`captures_dir/db_dir/outbox_db/vision_db/state_dir/logs_dir/media_dir`，全部由数据根推导，不写死盘符 |
| `src/redact.rs` | 凭据打码：`redact_wecom_webhook`（留 `...key=***`）、`redact_yaml_value` / `redact_config`（wecom_bot.webhook、wxpusher.app_token/uid、serverchan.sendkey、gallery.token）、`redact_text`（日志行） |
| `src/event.rs` | `EventRecord { id, ts_ms, kind, label, person_id, cluster_id, name, hits, snapshot_path, video_path, prompt, meta_json }` |
| `src/store.rs` | `Db`（共享 SQLite 连接）、`EventStore`（`insert_event`/`get`/`list_recent`/`count`/`schema_version`）；schema 初始化 + 版本校验 |
| `src/outbox.rs` | `Outbox`：`enqueue`、`insert_event_and_enqueue`（**同一事务**，失败回滚）、`due(now,limit)`、`mark_ok`、`mark_fail(id, permanent, now, err)`、`mark_result(id, &DeliveryResult, now)`、`len_pending`、`list_all`、`get`、`count_status`；`backoff_ms` 指数退避 |
| `src/notify/mod.rs` | `Channel` trait、`Message{text, image_jpeg, video_path, owner, severity, ts_ms}`、`Transport` trait（`post_json` / `post_form` / `post_multipart`）、`DeliveryResult`、`classify_http`、`build_channel`、base64/MD5、`webhook_key`、`iso8601_utc`、`VideoTranscoder` |
| `src/notify/wecom_bot.rs` | 企业微信机器人：文字 / 图片（base64+md5）/ 录像（`upload_media?key=&type=file` → `file` 消息）；上传前体积检查 `min(video.max_mb, 20)` MB，超限降级只发文字；可 `.with_transcoder()` 注入压缩器 |
| `src/notify/webhook.rs` | 通用 webhook：JSON POST `{event,kind,severity,time,text,owner,has_image,image_base64}`；图片 ≤ `max_image_mb` 才内联 |
| `src/notify/wxpusher.rs` | WxPusher：仅文字，`code==1000` 成功 |
| `src/notify/serverchan.rs` | Server酱：仅文字（form `title`/`desp`），`code==0` 成功 |
| `src/notify/http.rs` | `UreqTransport`（ureq 3 + 平台 TLS）；仅 CLI `--send` 使用 |
| `src/policy.rs` | `compose_enter(&EnterSignal)`：owner→「本人进入房间」；known→「{name}进入房间」；stranger→「陌生人进入房间（第 N 次出现）」；`ClusterUpdate.prompt==true` 时追加「这个陌生人已出现 N 次，是否标记身份？」并另产 `kind=stranger_mark_prompt` 事件；blocked/ignored 亦覆盖。模板集中在 `policy::templates` |
| `src/bin/rw-core-cli.rs` | CLI（见下） |

## 数据库（默认 `var/db/outbox.db`）

- `meta(key, value)`：`schema_version = 1`。打开时校验：版本更高报错拒绝，更低报错要求迁移。
- `events(id, ts_ms, kind, label, person_id, cluster_id, name, hits, snapshot_path, video_path, prompt, meta_json)`
- `outbox(id, event_id, channel, payload_json, dedup_key, attempts, next_attempt_at, status, last_error, created_ms, delivered_ms)`
  - `status`: `pending` | `delivered` | `failed_permanent` | `expired`
  - `dedup_key` 唯一（NULL/空 = 不去重），重复入队幂等返回 `None`
  - 容量上限 `outbox.max_pending`：超出时把最旧的 `pending` 标为 `expired`
  - 退避：`next = now + min(outbox.initial_backoff_ms * 2^(attempts-1), outbox.max_backoff_ms)`（默认 5s 起、24h 封顶）
  - 永久失败：`mark_fail(id, true, ...)` 或 `classify_http` 判定的 4xx（非 401/403/429）→ `failed_permanent`，`due()` 不再返回
  - **同事务**：`Outbox::insert_event_and_enqueue(&mut ev, channel, dedup_key, payload_json, now)` 写 `events` + `outbox` 一步提交，任一失败整体回滚，并回填 `outbox.event_id`

## 配置键（核心段）

```yaml
notify:
  channel: wecom_bot            # wecom_bot | webhook | wxpusher | serverchan | none
  channels: null                # null=回退 channel；[]=禁用；列表=多渠道扇出
  title: 房间有人进入
  wecom_bot:
    webhook: "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=..."   # 只放 config.local.yaml
    send_video: true
    events: true                # T2 起真实生效：入队/worker/渠道三层过滤
    video: { max_mb: 18, width: 854, fps: 12, audio: true, ffmpeg: null }
  wxpusher: { app_token: "", uid: "", events: true }
  serverchan: { sendkey: "", events: true }
  webhook: { url: "", timeout_seconds: 10, max_image_mb: 1, events: true }
outbox:
  database: var/db/outbox.db    # 事件表也在这个库（无独立 events.db）
  media_dir: var/outbox
monitor: { heartbeat_url: "", heartbeat_fail_url: "", heartbeat_start_url: "", heartbeat_timeout_seconds: 10 }
storage: { max_total_gb: 20, min_free_gb: 3, check_minutes: 10, protect_seconds: 300, warn_days: 7 }
vision: <rw_vision::VisionConfig 全部默认值>
# 注：旧示例中的 notify.*.digest（每日摘要，无调度）、monitor.heartbeat_interval_seconds、
# storage.database/status、gallery.*、outbox.max_age_days/max_total_mb 均已确认无消费方，
# 0.2.10 起从默认模板移除（结构体字段保留兼容，缺省值生效）。
```

路径归一：`vision.models.*`、`snapshot.dir`、`storage.database/status`、`outbox.database/media_dir`、`detector.*`、`face.model`、`identity.owner_file`、`voice.cache_dir`、`health.*`、`guardian.*` 的相对路径一律按数据根（配置目录，或 `--root`）转绝对；绝对路径原样保留。

## CLI

```
rw-core-cli [--config PATH] [--root DIR] <命令>
  config show [--json]               # 凭据打码输出
  config set <key>=<value>...        # 只写同目录 config.local.yaml（最小增量），不回显值
  event demo [--kind owner|known|stranger] [--hits N] [--prompt]
  outbox list [--limit N]
  outbox drain --dry-run [--limit N]
  notify test [--channel NAME] [--text TEXT] [--send]   # 默认不联网，只打印将发送内容（打码）
```

真实发送示例（需要 `config.local.yaml` 里填真实企业微信 webhook）：

```
rw-core-cli --config config.yaml notify test --channel wecom_bot --send
```

## 给 P2b / P2c 的调用示例

```rust
use rw_core::{load_config, compose_enter, EnterSignal, Outbox, EventStore, Message};
use rw_vision::PersonKind;

// 1) 配置 + 数据路径
let cfg = load_config(std::path::Path::new("config.yaml"))?;
let paths = rw_core::DataPaths::new(std::path::Path::new(".")); // P2c 用实际数据根
let outbox = Outbox::open(std::path::Path::new(&cfg.outbox.database), &cfg.outbox)?;

// 2) 识别结果 → 文本 + 事件（owner/known/stranger/prompt）
let out = compose_enter(&EnterSignal {
    ts_ms: now_ms, kind: PersonKind::Stranger, name: None,
    cluster: Some(&cluster_update), hits: cluster_update.hits,
    person_id: Some(cluster_update.person_id),
    snapshot_path: Some(&jpg_path), video_path: None,
});
let payload = serde_json::json!({"text": out.text, "severity": out.severity}).to_string();
let (event_id, outbox_id) = outbox.insert_event_and_enqueue(
    &mut out.event.clone(), "wecom_bot", Some(&out.dedup_key), &payload, now_ms,
)?; // 同一事务
if let Some(mut pev) = out.prompt_event.clone() { EventStore::new(outbox.db().clone()).insert_event(&mut pev)?; }

// 3) worker：due → channel.send → mark_result（失败自动退避 / 永久失败入终态）
let ch = rw_core::build_channel("wecom_bot", &cfg.notify, std::sync::Arc::new(rw_core::notify::http::UreqTransport::new()))?;
for item in outbox.due(now_ms, 20)? {
    let msg = Message { text: "…".into(), image_jpeg: Some(jpeg), video_path: None, ..Default::default() };
    let res = ch.send(&msg);
    outbox.mark_result(item.id, &res, now_ms)?;
}

// 4) P2b 注入录像转码器（ffmpeg）：实现 rw_core::notify::VideoTranscoder
//    let bot = WeComBot::from_config(&cfg.notify.wecom_bot, transport).with_transcoder(Arc::new(FfmpegTranscoder { .. }));
```

## 已知限制 / 未验证

- 录像压缩未实现：`VideoTranscoder` 接口已留，未注入时超 `max_mb` 不发送录像文件——T2 起会发送明确的「未推送」说明并把该投递标为非成功（不再重试、不谎称已压缩）；小录像按实际产物发送文件消息。
- `outbox.max_age_days` / `max_total_mb` 定期清理仍未实现；两键已确认零消费并从默认模板移除（0.2.10）。
- 重试会重发整条消息（图片+文字），为 at-least-once 语义。
