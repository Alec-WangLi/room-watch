# rw-agent

room-watch 监控主干：把 `rw-media`（采集/门控/YOLO/抓拍/录像）+ `rw-vision`（低光/质量门控/SCRFD/ArcFace/陌生人聚类）+ `rw-core`（策略/事件/outbox/渠道）串成**可运行主循环**，并提供 `rw-agent-cli`。

## 模块

| 文件 | 职责 |
|---|---|
| `src/pipeline.rs` | 可单测核心：抓拍（`snapshot_path`+`write_jpeg`）→ 录像触发（`Recorder::start`，mp4 与 jpg 同名）→ 人脸识别（`FrameRecognizer` 注入，生产实现 `VisionRecognizer` 走 `OnnxVision::analyze_roi`）→ `MultiFrameAggregator` + `TemplateStore::decide` + 阈值 high/low → 陌生人 `StrangerIndex::observe` → `rw_core::policy::compose_enter` → 事件入库 + outbox 扇出（`dry_run` 时抓拍/录像/事件照常写，只是不入推送队列） |
| `src/watcher.rs` | 主循环：采集（`open_source`）→ `MotionGate::should_infer`（`busy=is_busy(recording,last_detection_at,now,idle_grace_seconds)`）→ `YoloDetector::detect` → `TriggerTracker.observe` → pipeline；录像保留到「最近一次检测后 `hold_seconds`」或 `record.max_seconds` 强制收尾；设备源失败/超时按 `camera.reconnect_seconds`→`reconnect_max_seconds` 指数退避重连并 `gate.reset()`；outbox worker 线程（`due → build_channel(UreqTransport) → send → mark_result`，dry-run 不启动）；状态/日志/stop 处理 |
| `src/guardian.rs` | 守护：spawn 同 exe `watch --foreground`；异常退出（非 graceful+0、未 paused、无 stop.request）按 `guardian.restart_delay_seconds` 指数退避重启（封顶 `max_backoff_seconds`）；历史追加 `guardian_history.jsonl`；`--once` 只拉起一次 |
| `src/control.rs` | 手写参数解析 + `watch/guard/start/stop/status` 实现；pid 存活用 `OpenProcess`/`GetExitCodeProcess`（不引依赖） |
| `src/bin/rw-agent-cli.rs` | CLI 入口 |

## 行为细节（实现值）

- **录像收尾**：触发开始 → 每次 `YoloDetector` 检测到人刷新 `last_detection_at`；门控 `busy` 期间每帧都会推理。收尾条件：`now - 最近一次检测到人 ≥ hold_seconds`（`record.idle_stop_seconds`，否则 `record.hold_seconds`，默认 **8s**），或录像时长 ≥ `record.max_seconds`（默认 300s，强制收尾）。
- **触发冷却**：`detector.cooldown_seconds`（默认 30s），同一在场期间避免重复触发。
- **无有效脸策略**：`identity.unknown_policy`：`alert`（默认，按陌生人报，hits=1 无聚类）｜`ignore`（按 ignored 静默：只落事件不入队）。识别报错同样按该策略降级并在事件结果/日志/status 记 `last_error`。
- **模板库**：`identity.store`（可覆盖）否则 `<root>/data/identity/templates.json`（即 `rw-vision-cli enroll --store` 产物）；文件不存在 = 空库，所有人按陌生人聚类。
- **陌生人提醒**：第 3 次（`vision.stranger.prompt_after_hits`）由 `StrangerIndex` 置 `prompt=true`；主事件文本追加问句，另落一条 `kind=stranger_mark_prompt` 事件；prompt 事件按 `cluster_id` 查重，同簇只落一次（dry-run 与真实入队同规则）。
- **多渠道**：`rw_core::config::effective_channels`（`notify.channels` 回退 `notify.channel`，过滤 none/log）。单渠道用 `Outbox::insert_event_and_enqueue`；多渠道在同一事务里写一条事件 + 逐渠道 `enqueue_conn`（不会重复写事件；rw-core outbox 的 `dedup_key` 全局唯一，多渠道时追加 `@channel:<name>` 后缀避免渠道间互相吞）。
- **dry-run**：抓拍、录像、事件照常落盘/入库（与真实运行一致），只是不写 outbox、不启动发送线程（即不入推送队列、不外发）；`notify.channel: none` 同样只落事件。
- **视频投递**：outbox payload 存 `video_path`，worker 发送时仅当 mp4 已存在才带上（刚入队时录像可能还在录，worker 可能只发文字；后续可改为收尾后再入队）。

## 文件约定（`--root DIR` 下）

| 文件 | 内容 |
|---|---|
| `var/state/status.json` | `pid, started_at, started_ms, heartbeat_at, heartbeat_ms, state(running|stopped|error), source, frames, events_today, last_event_at, last_error, dry_run, recording, version, detail`；心跳每 1s 刷新（≤2s）；原子写（`.tmp`→rename） |
| `var/state/last_exit.json` | `reason(graceful|source_error|camera_error|config_error|panic), at, at_ms, code, frames, detail`；code：0 正常停止，1 配置/模型错误，2 有限源错误，3 摄像头源初始化错误 |
| `var/state/stop.request` | 停止请求（`stop` 写入；watcher 优雅退出时**消费删除**） |
| `var/state/paused` | 用户暂停标记（`stop` 写入、`start` 清除；guardian 见之退出不再拉起；`watch` 本身不理会） |
| `var/state/guardian_history.jsonl` | guardian 事件：`spawn / child_exit / restart{restart_count,delay_seconds} / stop{why} / once_exit` |
| `var/logs/agent.log` | watcher 日志；超过 2MB 滚动为 `agent.log.old` |
| `var/logs/guardian.log` | guardian 日志 |
| `var/db/outbox.db` | 事件 + outbox（rw-core） |
| `var/db/vision.db` | 陌生人聚类（rw-vision） |
| `data/captures/<YYYY-MM-DD>/<HHMMSS>.jpg` + 同名 `.mp4` | 抓拍/录像 |

## CLI

```bash
# 前台运行（默认源：camera.source 否则 device:<camera.index>；device:N / images:DIR / ffmpeg:FILE 透传 rw-media）
rw-agent-cli watch --foreground --dry-run --source images:D:/frames --max-frames 10 --config D:/case/config.yaml --root D:/case
# 后台启动 guardian（清除 paused/stop.request，立即返回）
rw-agent-cli start --dry-run --config D:/case/config.yaml --root D:/case
# 停止：写 stop.request + paused，等待 last_exit/进程退出（≤20s 超时）
rw-agent-cli stop --root D:/case
# 状态：心跳新鲜（health.stale_after_seconds → heartbeat.stale_after_seconds → 120s）且 pid 存活且 state=running → online=true
rw-agent-cli status --root D:/case
rw-agent-cli status --json --root D:/case
# 守护循环（--once 只拉起一次不重启）
rw-agent-cli guard --once --dry-run --source images:D:/frames --max-frames 1 --config D:/case/config.yaml --root D:/case
```

`--config` 默认 `<root>/config.yaml`，相对路径按 `--root` 解析。`start` 在 Windows 以 `CREATE_NO_WINDOW|DETACHED_PROCESS` 启动同 exe 的 `guard`。`Ctrl-C`/SIGINT 在 Windows 不保证处理，统一用 `stop`。

## 构建与运行环境

```bash
export PATH="/d/Rust/cargo/bin:/d/Rust/mingw64/bin:$PATH" RUSTUP_HOME='D:\Rust\rustup' CARGO_HOME='D:\Rust\cargo' ORT_DYLIB_PATH='D:\Rust\onnxruntime\onnxruntime.dll'
cd "<repo>/rw" && cargo test && cargo build --release
```

- 模型路径：`vision.models.*` 与 `detector.onnx_model` 相对路径按 `--root` 归一，测试时可指向 `rw/models` 绝对路径。
- 测试钩子（仅测试，勿用于生产）：`RW_AGENT_TEST_FAKE=1` 跳过 ORT 模型加载（不检测/不识别）；`RW_AGENT_TEST_FRAME_DELAY_MS=<ms>` 每帧延迟；`RW_AGENT_TEST_CRASH=1` 启动即写 `last_exit{camera_error,3}` 并退出 3（验证 guardian）。

## P3（Tauri UI）接入说明

- **状态**：轮询/读取 `var/state/status.json` + `last_exit.json`，或直接调 `rw-agent-cli status --json`，字段见 `control::StatusReport`：
  `online, state, pid, pid_alive, heartbeat_fresh, heartbeat_age_seconds, stale_after_seconds, started_at, heartbeat_at, source, frames, events_today, last_event_at, last_error, dry_run, recording, paused, stop_requested, recent_events[{id,ts_ms,at,kind,label,name,hits,prompt}]`。
- **控制**：`start` / `stop`（会写 `paused`，UI 的「开始监控」需调 `start` 清除 paused）/ 重启；也可自身写 `stop.request`。状态显示：「继续监控」= 清 `paused`（或 `start`）。
- **事件/相册**：`var/db/outbox.db` 的 `events` 表（`snapshot_path`、`video_path` 成对同名）；`data/captures/<日期>/`。
- **人物/聚类**：`var/db/vision.db`（rw-vision `StrangerIndex`）；`stranger_mark_prompt` 事件（`cluster_id`）触发「标记身份」UI；`rw-vision-cli enroll` 写 `data/identity/templates.json`。
- **已接入（P2d/T4/T6/T9 后）**：TTS 语音（rw-aux，按身份矩阵与 `voice_rules`）、自启注册（rw-aux）、存储清理（`storage.*`，rw-core retention）、外部心跳（`monitor.heartbeat_url`，留空显式关闭）。**仍未做**：outbox 按 `max_age_days`/`max_total_mb` 的定期清理（这两个键已确认零消费，0.2.10 起从默认模板移除）、每日摘要（digest）推送（相关键仅解析，无调度）。
