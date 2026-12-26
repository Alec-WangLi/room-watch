# rw-aux — 语音播报 / 外部心跳 / 开机自启

> P2d 交付。Windows only；不联网（心跳只打用户显式配置的 URL）。

## 模块

| 模块 | 文件 | 说明 |
|---|---|---|
| `voice` | `src/voice.rs` | SAPI TTS 播报：`Voice::speak(text)` 非阻塞入队，后台 worker 顺序播报 |
| `heartbeat` | `src/heartbeat.rs` | `Heartbeat::maybe_ping(now_ms, url, interval_minutes, timeout_seconds)` 定时 GET |
| `autostart` | `src/autostart.rs` | HKCU 注册表 Run 键增/删/查（advapi32 FFI，不引入 winreg） |
| CLI | `src/bin/rw-aux-cli.rs` | `say` / `heartbeat --test` / `autostart` |

## 实现选择与行为

### 语音（SAPI TTS）
- **后端**：`powershell.exe -NoProfile -NonInteractive -Command` 调 `System.Speech.Synthesis.SpeechSynthesizer`
  （SAPI5 托管封装）。选择理由：本机工具链为 `x86_64-pc-windows-gnu`，直接 COM `ISpVoice` 需手写 vtable 且易出链接问题；
  PowerShell 是系统自带，无需额外依赖。文案/语速/音量/语音名筛选通过环境变量传入，避免转义与注入。
- **队列**：`std::sync::mpsc::sync_channel(4)` + 后台线程；`speak()` 不阻塞主循环；队列满返回 `QueueFull` 丢弃。
  同文案冷却（`voice.cooldown_seconds`，默认 60s）内不重复入队；不同文案互不影响。
- **`require_face`**：由调用方决定是否调用。`should_speak_alert(cfg, kind, face_detected)` 要求：
  `enabled` 且 `kind ∈ {owner_enter, known_enter, stranger_enter}` 且（`!require_face` 或 `face_detected`）。
- **音量为默认 `off` 语义**：完全不碰系统音量。旧配置的 `volume_mode: session` / `master`
  本批**不实现**，解析后一律按 `off` 处理（`effective_volume_mode()` 恒为 `"off"`，
  `touches_system_volume()` 恒为 `false`）；`ensure_system_volume` / `restore_system_volume` 仅解析不生效。
- **配置键**（旧 `config.yaml` 的 `voice` 段，缺省值）：`enabled=true`、`text="您已进入监控区域，请注意"`、
  `require_face=true`、`cooldown_seconds=60`、`volume=1.0`、`rate=170`、`voice_contains="Chinese"`、
  `volume_mode="off"`。`rate`（旧的 wpm 风格）按 `(rate-200)/20` 折算为 SAPI `Rate`（-10..10，170→-2）；
  `volume` 0..1 映射 SAPI `Volume` 0..100。
- **未实现/限制**：旧版的预处理响度增强（loudness 段、WAV 缓存、winsound 播放）未移植；
  本实现直接 SAPI `Speak`，峰值可能偏小（旧版实测约 -11.8 dBFS）。**能否真的出声无法自动判断**：
  `say` 冒烟只证明调用链成功/失败清晰，可听性未验证（需人耳）；无音频设备时 SAPI 可能静默成功或报错，如实记录。

### 心跳
- `Heartbeat::maybe_ping(now_ms, url, interval_minutes, timeout_seconds)`：
  - URL 为空或含 `replace_me` → `SkippedNoUrl`（不联网）；
  - `interval_minutes <= 0` → `DisabledInterval`；
  - 首次调用立即发（与旧 `roomwatch/heartbeat.py` `last_at` 为空即 due 一致），之后每 `interval_minutes` 一次；
  - `GET url`（旧版 `requests.get`），2xx 成功，其它状态码/网络错误 → `Failed(String)`，不 panic；
  - 失败同样更新上次发送时间（下个间隔重试）。
- **配置键**：`monitor.heartbeat_url`、`monitor.heartbeat_timeout_seconds`（默认 10，最小 1）；
  间隔 `heartbeat.interval_minutes`（默认 30；0 关闭）。旧 `monitor.heartbeat_interval_seconds` 本批未使用。
- `fail_url` / `start_url` 已解析进 `HeartbeatConfig`，本批未接入（留给后续健康联动）。

### 开机自启
- 写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，值名 `room-watch`；用户级，无需管理员。
- 默认命令：同目录优先 `rw-agent-cli.exe start`，否则当前 exe `start`（带引号）。
- CLI：`autostart --enable | --disable | --status [--value-name N] [--key PATH] [--command CMD]`
  - 只支持 HKCU（`HKCU\...` 或 `HKEY_CURRENT_USER\...`），其它 hive 拒绝；
  - **真实 Run 键只允许只读 `--status`**；自动化测试使用 `--key HKCU\Software\room-watch-autostart-test` 并在测试内清理。

## 接入 rw-agent（最小接线）
- watcher：`PipelineOutcome.face_detected`（本帧是否识别到脸观测）新增；产出 `owner_enter/known_enter/stranger_enter` 时调
  `should_speak_alert` + `voice.speak(&cfg.text)`；入队/冷却/队列满写 `agent.log`；播报失败记 `last_error` 与日志，不影响主流程；
  退出时 `voice.shutdown(800ms)` 等 worker 收尾（超时只记日志）。
- guardian：`maybe_start_heartbeat` 后台线程按间隔调 `Heartbeat::maybe_ping`；URL 空或间隔 0 不启动线程（不联网），
  结果写 `guardian.log`（`heartbeat ok status=...` / `heartbeat failed: ...`）。
- rw-core 未改动：`voice`/`heartbeat` 走 `AppConfig` 已有透传段，`monitor` 走强类型段。

## CLI
```bash
rw-aux-cli say --text "您已进入监控区域，请注意" --root <data-root>
rw-aux-cli heartbeat --test --url http://127.0.0.1:<port>/ping
rw-aux-cli autostart --status
rw-aux-cli autostart --enable --key "HKCU\Software\room-watch-autostart-test" --value-name room-watch-test
rw-aux-cli autostart --disable --key "HKCU\Software\room-watch-autostart-test" --value-name room-watch-test
```
`--json` 可输出机器可读结果。`say` / `heartbeat` 失败返回 1；参数错误返回 2。

## 测试
- 单测（voice 7 + heartbeat 5 + autostart 2）+ 集成（autostart_reg 2 + cli_smoke 3）+ rw-agent 接线单测 2
- 注册表测试只用测试键并清理；心跳单测/CLI 冒烟均用本地 `TcpListener` mock，不访问外网。
