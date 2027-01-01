# rw-media

监控视觉采集链 crate：采集 → 静止门控 → YOLOv8n 人形检测（ort）→ 触发确认 → JPEG 抓拍 → H.264 录像（预录 + 优雅收尾）。

## 模块
- `capture.rs`：`FrameSource` trait（`open / next_frame(timeout) / close`）。离线源 `images:DIR`（按文件名序读 jpg/png）、`ffmpeg:FILE`（ffmpeg 解码 mp4 为 rgb24 管道）；真摄像头 `DeviceSource`（ffmpeg dshow，枚举见 `list_devices`）；T3 起支持 `rtsp://`（TCP、超时、固定宽高 rgb24、首帧预取）与存在的本地视频文件路径（裸文件 `-stream_loop -1` 循环播放）。
- `gate.rs`：`MotionGate`，移植旧 `roomwatch/gate.py`（缩小灰度帧差 + `diff_threshold` + 变化像素占比）。`is_busy()` 与调用方传 `busy=true` 实现旧版 F.2 三道保险（录像/刚检测到人期间无条件推理、每 `force_every_seconds` 强制一次、门控不改检测语义）。
- `detector.rs`：`YoloDetector`（ort `=2.0.0-rc.15` load-dynamic；640 letterbox 保持宽高比；只取 person=class 0；标准 NMS；输出原图坐标框）与 `TriggerTracker`（连续 `trigger_frames` 命中才触发，中断重计，`reset()` 后可再触发）。
- `snapshot.rs`：JPEG 抓拍，`<captures_root>/<YYYY-MM-DD>/<HHMMSS>.jpg`；录像同名并列 `.mp4`（`video_path_for`）。时间用注入的 `LocalStamp`（Windows 上 `now()` 调 kernel32 `GetLocalTime`）。
- `record.rs`：`PreRollBuffer` 环形预录（按 fps 存最近 N 帧 JPEG 字节，带 `pre_roll_max_bytes` 内存上限淘汰最旧）+ `Recorder`（ffmpeg 子进程 rawvideo 管道输入；编码器自动探测回退 `h264_mf → h264_nvenc → libx264`；`stop()` 关闭 stdin 让 ffmpeg 写完 moov，带 `join_timeout_seconds` 超时强杀兜底）。
- `src/bin/rw-media-cli.rs`：`probe / detect / gate / record` 四个子命令。

## 配置键（沿用旧 config.yaml；`--config PATH` 可选，缺省值对齐旧版）
| 段 | 键（默认） |
|---|---|
| camera | index=0, source=null, width=1280, height=720, fps=10, open_timeout_ms=5000, read_timeout_ms=5000（`reconnect_seconds`/`reconnect_max_seconds` 由 rw-agent watcher 消费，本 crate 透传） |
| gate | enabled=true, width=160, diff_threshold=12, min_changed_ratio=0.004, force_every_seconds=3.0, idle_grace_seconds=4.0 |
| detector | onnx_model=models/yolov8n.onnx, imgsz=640, conf=0.55, iou=0.45, threads=2, trigger_frames=3（`cooldown_seconds` 由 rw-agent watcher 消费） |
| snapshot | dir=data/captures, jpeg_quality=90 |
| record | enabled=true, pre_roll_seconds=8, pre_roll_jpeg_quality=80, pre_roll_max_mb=128, idle_stop_seconds=20（rw-agent 消费）, max_seconds=300, queue_size=120, ffmpeg=ffmpeg, ffmpeg_encoder=auto, join_timeout_seconds=8 |

`--config` 走本 crate 的段解析（只读上述 5 段，未知键忽略）；也可直接传旧 `repo/config.yaml`。

## CLI 用法
```bash
rw-media-cli probe  [--device N] [--out JPG] [--config PATH]
rw-media-cli detect --img FILE [--runs N] [--model PATH] [--config PATH]
rw-media-cli gate   --images DIR [--threshold N] [--config PATH]
rw-media-cli record --source images:DIR|ffmpeg:FILE [--seconds N] [--out DIR] [--trigger motion|person] [--config PATH]
```
- `probe`：用 `ffmpeg -list_devices` 枚举 dshow 设备并打印视频/音频列表；尝试抓 1 帧存 jpg（默认 `<root>/var/media/preview.jpg`）。无设备/被占用/读不到帧时输出明确错误，exit≠0，不 panic。
- `detect`：YOLO 推理，打印每轮耗时、均值与检测框；模型查找顺序 `RW_MODELS_DIR` → cwd → config 同目录 → exe 上方 `models/`。
- `gate`：按文件名序跑门控，输出 `frames / seq(I=推理 .=跳过) / inferred / skipped / motion_hits / skip_ratio`；`--threshold` 覆盖 `gate.diff_threshold`。
- `record`：`--seconds` 为触发后的录制时长上限；`--out DIR` 直接作为抓拍根目录（下有 `<日期>/<HHMMSS>.jpg` 与同名 `.mp4`）。`--trigger motion`（默认，门控检测到画面变化即触发，便于离线合成源验证）或 `person`（YOLO + TriggerTracker 连续 `trigger_frames` 帧确认）。输出 jpg/mp4 路径与字节数、编码器与写入帧数。

运行需要 `ORT_DYLIB_PATH` 指向 `onnxruntime.dll`、`ffmpeg/ffprobe` 在 PATH、模型在 `rw/models/yolov8n.onnx`（或 `RW_MODELS_DIR`）。

## 依赖与选型说明
- `ort`：与 rw-vision 相同 `=2.0.0-rc.15` + `load-dynamic` + `api-31`（GNU 工具链不能用 download-binaries）。
- `image`（png/jpeg；解码、letterbox 缩放、JPEG 抓拍/预录帧编码）。
- `serde` / `serde_json` / `serde_yaml`（配置解析）；`rw-core`（`DataPaths` 路径推导）。
- **采集选型**：优先方案是 nokhwa/Media Foundation；本机 registry 缓存无 nokhwa 绑定依赖树，在本次执行预算内未尝试拉取编译，改用**已有的 ffmpeg 9.0 dshow**（实测可枚举到 `EMEET SmartCam C60E 4K` 并出帧），属 brief 允许的兜底路线。`FrameSource` trait 隔离，后续可无缝替换为 MF/nokhwa 实现。
- **编码选型**：`ffmpeg -f rawvideo -pix_fmt rgb24 -i pipe:0 -c:v <enc> -pix_fmt yuv420p -movflags +faststart`；启动前用 lavfi 小样实测候选编码器可用性并缓存结果。音频/音轨不在本批（留 P2d）。
- **摄像头独占**（旧版 F.1）：设备被占用时 ffmpeg 报错会连同 stderr 尾部返回；`rw-media-cli` 单命令本身不自动重连，常驻重连（`camera.reconnect_seconds` → `reconnect_max_seconds` 指数退避）由 rw-agent watcher 实现。

## 测试
`cargo test`（在 `rw/` 下）含 rw-media 单元测试：门控边界、TriggerTracker 连续/中断、letterbox/decode/NMS、预录环与内存上限、命名配对、配置默认值、dshow 设备解析。ffmpeg 编码与真实摄像头由 CLI 集成命令验证（见 `work/notes/P2b-progress.md`）。
