# room-watch 使用说明（Windows x64 · 0.2.11）

本目录是自包含的绿色版：解压到一个**纯英文、无空格的目录**（例如 `D:\room-watch`）即可使用，无需安装、无需管理员权限。看护核心功能离线即可运行；会联网的场景只有：检查更新（默认关闭自动查，手动「检查更新」会联网）、事件通知推送、以及您自己配置的外部心跳地址。

## 0. 安装版（setup.exe）

如果您拿到的是 `room-watch-0.2.11-setup.exe` 安装程序（而不是绿色 zip）：

- **安装**：双击 `setup.exe`。本程序没有代码签名证书，Windows SmartScreen 可能提示「未知发布者」——点「更多信息」→「仍要运行」。然后一路「下一步」：
  - **选择安装目录**：默认 `%LOCALAPPDATA%\Programs\room-watch`（当前用户目录，**不需要管理员权限**），可改成任意您有写入权限的目录（例如 `D:\room-watch`）。
  - **组件**：主程序必装；「创建桌面快捷方式」**默认勾选**（取消勾选即不创建桌面快捷方式，不会删除已有的）。
  - **完成**：可勾选「运行 room-watch」直接启动。
- **数据位置**：安装版的程序装在安装目录，运行数据固定在 `%LOCALAPPDATA%\room-watch`（`config.yaml`、`config.local.yaml`、`data\`、`var\`）。程序与数据分离，升级或重装不会丢失配置、人物与抓拍。安装版首次启动会按安装目录自动生成带正确模型路径的 `config.yaml`。
- **升级**：先关闭正在运行的程序（安装器也会检测并询问是否自动关闭；静默安装会直接结束 `rw-app.exe` / `rw-agent-cli.exe` 后继续），运行新版 `setup.exe`，默认沿用上次安装目录（也可改），覆盖程序文件即可；`%LOCALAPPDATA%\room-watch` 中的数据不受影响。安装/升级收尾时，若您此前**期望监控运行**（监控在跑或未被主动停止），安装器会自动把监控重新拉起，无需手动启动；若您主动停止过监控，则不会被自动拉起。
- **卸载**：Windows「设置 → 应用 → 已安装的应用」找到 **room-watch 房间进入抓拍** → 卸载；或运行安装目录里的 `uninstall.exe`。卸载会移除程序文件、快捷方式、卸载项并关闭开机自启，随后询问「是否同时删除配置、人物与抓拍数据？」，**默认「否」保留** `%LOCALAPPDATA%\room-watch`。静默卸载 `uninstall.exe /S` 同样保留数据。
- **静默安装**（批处理/脚本）：`room-watch-0.2.11-setup.exe /S /D=D:\room-watch`（`/D=` 必须是最后一个参数且不带引号）。
- **从旧便携版迁移**：把旧目录的 `config.local.yaml`、`data\`、`var\` 复制到 `%LOCALAPPDATA%\room-watch`（没有就先创建该目录）。`config.yaml` 不需要复制——安装版会自动生成带正确模型路径的配置（若您改过旧 `config.yaml` 中的非模型参数，请自行比对合并）。
- **更新方式**：界面「设置 → 系统 → 检查更新」会联网检查 GitHub Releases 上的新版本；发现新版本后可一键下载并安装——下载包强制 SHA-256 校验（校验通过才允许安装），下载完成后**静默安装**（`/S`），装完自动重启 room-watch，快捷方式与数据都会保留（也可以继续手动下载新版 `setup.exe` 覆盖安装）。自动后台查更新默认关闭（`update.enabled: false`）；手动检查不受影响。

下面的第 1–9 节以绿色版目录布局为主；安装版除数据位置为 `%LOCALAPPDATA%\room-watch`（配置/人物/抓拍/日志都在这里）外，其余用法相同。

## 1. 目录里有什么

| 文件 | 说明 |
|---|---|
| `rw-app.exe` | 桌面界面（Tauri 2 / WebView2），双击启动 |
| `WebView2Loader.dll` | WebView2 加载器（界面进程 `rw-app.exe` 必需，须与 exe 同目录） |
| `rw-agent-cli.exe` | 监控主循环与启停控制（界面会调用它） |
| `rw-core-cli.exe` / `rw-aux-cli.exe` / `rw-media-cli.exe` / `rw-vision-cli.exe` | 配置/通知/自启/摄像头/识别的命令行工具 |
| `onnxruntime.dll`（及 `onnxruntime_providers_shared.dll`） | ONNX Runtime 1.31.0 推理运行时（MIT） |
| `ffmpeg.exe` | FFmpeg 9.0 full 单文件（约 222 MB，用于摄像头采集与录像编码） |
| `models/*.onnx` | 人脸检测/识别（SCRFD + ArcFace）与人体检测（YOLOv8n）模型 |
| `config.yaml` | 默认配置模板（首次运行会自动生成；一般不用手改） |
| `config.local.yaml` | **运行时自动创建**：界面保存的本机设置（webhook、密码等）写在这里 |
| `sha256.txt` | 本目录各文件的 SHA-256 清单 |

## 2. 首次运行

1. 解压后进入目录，双击 `rw-app.exe`（Windows 11 自带 WebView2，Win10 若缺请先装 Microsoft Edge WebView2 Runtime）。
2. 程序把数据根目录当作数据存储位置：绿色版是 exe **所在目录**，安装版是 `%LOCALAPPDATA%\room-watch`（见第 0 节）。首次运行会自动生成 `config.yaml`（若不存在），并创建 `data/`、`var/`。
3. 界面打开后「概览」显示监控状态（默认未启动）。

## 3. 设置摄像头

- 界面「设置 → 摄像头」：填写摄像头编号（0 通常是第一个）或地址（`rtsp://...` 或本机视频文件的完整路径，可用于对准门口的录像回放画面），保存即可（写入 `config.local.yaml`；带密码的地址不会回显，含掩码 `***` 的地址不会被当成真密码保存）。
- 不知道本机摄像头编号？在目录里打开终端运行：
  ```
  rw-media-cli.exe probe
  ```
  会列出可用视频设备。「测试画面」/`probe` 测的是**实际将使用的来源**：填了未保存的 RTSP 或文件草稿时测的就是该地址（而非拿本机摄像头画面冒充）。

## 4. 设置企业微信通知

- 界面「设置 → 通知」：把企业微信群机器人 Webhook 地址粘贴进去保存（界面只显示掩码）。
- 点击「测试通知」默认只做**预览**（不联网）；勾选发送需要再次确认才会真正发一条测试消息。
- 通知支持**多渠道并行**：企业微信机器人 / 通用 Webhook / WxPusher / Server酱（Serverchan）可同时启用，填了哪几个就同时推送到哪几个。除企业微信外的渠道可在 `config.local.yaml` 中按注释填写。

## 5. 启动监控

- 界面「设置 → 监控」点击启动/停止，或在概览页控制；状态每分钟刷新（也可切回页面触发刷新）。
- 命令行方式（便于排障）：
  ```
  rw-agent-cli.exe status --json
  rw-agent-cli.exe start
  rw-agent-cli.exe stop
  rw-agent-cli.exe watch --foreground        # 前台运行看日志（先 stop）
  ```
- 识别到陌生人时照常推送；同一个陌生人第 3 次出现后追加「标记身份」提醒，可在「人物」页标记为已知/忽略/拉黑。
- 命令行附加参数（排障用）：
  ```
  rw-agent-cli.exe start source=rtsp://...   # 临时用指定来源启动一次（rtsp:// / 本地文件路径 / device:N / images:DIR）
  rw-agent-cli.exe start --dry-run           # 试跑：抓拍、录像、事件照常生成，只是不进推送队列（不外发通知）
  ```
- 「人物」页与事件搜索支持按中文标签筛选（如「本人」「家人」「访客」「陌生人」「拉黑」「忽略」，对应事件 kind owner/family/guest/stranger/blocked/ignored 进入等）。

## 6. 数据放在哪里

绿色版全部在程序目录内，备份/迁移直接复制整个文件夹即可；安装版全部在 `%LOCALAPPDATA%\room-watch` 内（与程序目录分离），备份/迁移复制该目录即可：

| 路径 | 内容 |
|---|---|
| `data/captures/<YYYY-MM-DD>/` | 抓拍 `.jpg` 与同名录像 `.mp4` |
| `data/identity/templates.json` | 已标记/已登记的人脸模板 |
| `var/db/` | 事件与推送队列库 `outbox.db`（事件表也在其中，无独立 `events.db`）、聚类库 `vision.db` |
| `var/logs/` | 运行日志 `agent.log` 等 |
| `var/state/` | 运行状态 `status.json`、上次退出 `last_exit.json` |

## 7. 开机自启

界面「设置 → 系统 → 开机自启」开关（写入当前用户注册表 `HKCU\...\Run`，不需要管理员；关闭即删除）。也可用：
```
rw-aux-cli.exe autostart --status --json
```

- 开机自启**默认开启**（首次运行时自动打开一次，之后以您的开关为准），并同时注册当前用户计划任务看门狗 `room-watch-watchdog`：登录后每 5 分钟幂等检查一次，仅在您期望监控运行（未主动停止）时把监控重新拉起；您主动点「停止」后看门狗不会把它拉回来。关闭开关会同时移除自启项与该计划任务。
- 命令行细节：
  ```
  rw-aux-cli.exe autostart --status --json
  rw-aux-cli.exe autostart --enable --registry-only   # 只写 HKCU 启动项，完全不碰计划任务
  rw-aux-cli.exe autostart --enable --key HKCU\Software\room-watch-test   # 非默认 --key 会派生独立测试任务名，不影响正式看门狗
  ```
  自启项与计划任务只要有一项操作失败即如实上报（界面 toast 区分部分成功），并返回非零退出码。
- 命令行查看 / 修改配置：
  ```
  rw-core-cli.exe config show           # 打印合并后配置（webhook/心跳/摄像头密码等凭据已脱敏；含 ui 段）
  rw-core-cli.exe config set notify.wecom_bot.webhook=...   # 写入 config.local.yaml；校验失败不落盘、不回显值
  ```
- 外部心跳关闭方法：界面「设置」清空心跳地址并保存，或在 `config.local.yaml` 里把 `monitor.heartbeat_url` 置空——留空即显式关闭外部心跳，并清除 `var/state/heartbeat_last.json`。

## 8. 常见问题

- **提示「未找到 rw-agent-cli.exe / rw-core-cli.exe / rw-aux-cli.exe」**：确认 exe 都在同一目录，不要只复制 `rw-app.exe` 出去。
- **录像失败 / 找不到 ffmpeg**：`ffmpeg.exe` 必须与 `rw-app.exe` 同目录（或加入系统 PATH）；不要在资源管理器里预览 222 MB 的 `ffmpeg.exe`。
- **识别失败 / 加载 onnxruntime 失败**：`onnxruntime.dll` 必须在 exe 同目录；模型在 `models/` 下且文件名与 `config.yaml` 一致。
- **摄像头打开失败**：设备可能被其它程序（相机、会议软件）独占；关闭后再试，或用 `rw-media-cli.exe probe` 确认编号。
- **界面空白**：确认系统有 WebView2 运行时；删掉 `var/` 下的状态文件后重启不会影响配置（会重新生成状态）。
- **查看日志**：`var/logs/agent.log`（监控）、`var/logs/guardian.log`（守护）。
- 界面里的保存设置只写 `config.local.yaml`，不会改动 `config.yaml` 模板。

## 9. 第三方组件与模型来源

- room-watch 本体：AGPL-3.0 开源（非商用）。
- ONNX Runtime 1.31.0（win-x64）：MIT 许可，https://github.com/microsoft/onnxruntime 。
- SCRFD / ArcFace 模型（`det_10g.onnx`、`w600k_r50.onnx`、`det_500m.onnx`、`w600k_mbf.onnx`）：InsightFace 官方 v0.7 模型包（buffalo_l / buffalo_sc），代码 MIT；发布的预训练权重仅限非商业研究用途，本项目按此非商用使用，来源 https://github.com/deepinsight/insightface/tree/master/model_zoo 。
- YOLOv8n 人形检测模型（`yolov8n.onnx`）：Ultralytics YOLOv8n（COCO），AGPL-3.0。
- FFmpeg 9.0 full build（`ffmpeg.exe`，由 gyan.dev 构建）：遵循其自带 GPL 许可分发，源码见 https://ffmpeg.org 。
- 各文件 SHA-256 见目录内 `sha256.txt`。
