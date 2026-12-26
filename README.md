# room-watch（Rust + Tauri 2 重写版）

Windows only、非商用、AGPL-3.0。本仓库是 room-watch 的 Rust + Tauri 2 全量重写版（当前 0.2.2）；早期 Python 版已从 `main` 移除，如需对照见 Git 历史与旧 tag。

## 目录结构

| 路径 | 说明 |
|---|---|
| `rw-core/` | 配置加载（主 YAML + `config.local.yaml` 深合并、相对路径归一）、事件 SQLite、outbox、通知渠道、CLI |
| `rw-vision/` | 低光增强 → 质量门控 → SCRFD 检测 → ArcFace 512 维 → 匹配 → 陌生人聚类 + 性能档位 + CLI |
| `rw-media/` | 摄像头/图片/视频采集（ffmpeg）、静止门控、YOLOv8n 人形检测、JPEG 抓拍、H264 预录/录像 + CLI |
| `rw-agent/` | watcher 主循环（media → vision → core → notify）、guardian 守护 + CLI（watch/start/stop/status/guard） |
| `rw-aux/` | SAPI 语音播报、外部心跳 ping、HKCU 自启 + CLI |
| `rw-app/` | Tauri 2 桌面壳：`src/lib.rs`（可测核心：状态/事件/人物/设置/启停）+ `src/main.rs`（命令薄封装）+ `default-config.yaml`（随包默认模板） |
| `ui/` | 前端（原生 TS + Vite），构建产物 `ui/dist` 被 `rw-app` 内嵌 |
| `models/` | ONNX 模型（约 211 MB，**不入库**；来源、SHA-256 与下载地址见 `models/SOURCES.md`，克隆后需自行下载到 `models/`） |
| `scripts/` | `build-dist.ps1`（P3d 绿色版打包）、`build-installer.ps1` + `installer/room-watch.nsi`（F2b NSIS 安装器）、`USAGE.md`（随包使用说明 `使用说明.md` 的源文） |
| `.cargo/config.toml` | **仓库不含此文件**：若仓库路径含中文导致 GNU dlltool 失败，可在本地自行创建并设置 `target-dir`（指向工作区外） |

## 构建 / 测试环境（GNU 工具链示例；原开发机无 MSVC）

```bash
export PATH="/d/Rust/cargo/bin:/d/Rust/mingw64/bin:$PATH"
export RUSTUP_HOME='D:\Rust\rustup' CARGO_HOME='D:\Rust\cargo'
export ORT_DYLIB_PATH='D:\Rust\onnxruntime\onnxruntime.dll'
# 在仓库根目录（含 Cargo.toml 的目录）执行 cargo 命令
```

> 上面的 `D:\Rust\...`、`/d/Rust/...` 是原开发机（无 MSVC、GNU 工具链）的示例路径，按自己的工具链位置替换。

- `cargo test`：全工作区单测 + 集成测试（需带 `ORT_DYLIB_PATH`；`rw-app` 的历史 demo 集成测试另需 `RW_P3C_DEMO_SRC` 等环境变量，未设置时自动跳过）。
- `cargo build --release --bin <cli>`：各 CLI 改完即可构建。
- **`rw-app` release 构建必须**：
  `CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 cargo build --release -p rw-app -j 1`
  （否则 rustc 可能 0xc0000005；根因未完全隔离）。前端改动 `npm run build`（在 `ui/`）后重新链接 `rw-app`。

## 打包分发（P3d 绿色版）

```powershell
# 在仓库根或任意位置（PowerShell 5.1 或 7 均可）：
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-dist.ps1
# 可附带参数：-FFmpegPath <ffmpeg.exe>  -OrtDir <onnxruntime.dll 所在目录>  -SkipBuild  -SkipZip
```

- 脚本基于 `$PSScriptRoot` 推导路径，不写死盘符根；自动执行 `ui` 的 `npm run build`、两次 `cargo build`（`rw-app` 带 LTO 关闭/`-j 1`，随后 5 个 CLI）、拷贝模型/ORT dll/ffmpeg/默认配置/说明、生成 `sha256.txt` 并打 zip。
- 产物：写到仓库**上一级**目录 `../dist/room-watch-0.2.2-win-x64/`（约 500 MB，其中 `ffmpeg.exe` 约 222 MB）与同名 `.zip`。
- 运行期约定（P3d 新增）：
  - 默认数据根 = `rw-app.exe` 所在目录（`--root` / `RW_ROOT` 优先）；
  - 首次运行若无 `<root>/config.yaml`，自动写入内嵌默认模板（`rw-app/default-config.yaml`）；
  - `record.ffmpeg` 为裸命令名（如 `ffmpeg`）且 exe 同目录有 `ffmpeg.exe` 时自动用同目录绝对路径；
  - 未设 `ORT_DYLIB_PATH` 且 exe 同目录有 `onnxruntime.dll` 时，`rw-vision` / `rw-media` 自动加载它。

## 安装模式与首次引导（F2a，app 0.2.0）

- 数据根解析顺序：`--root` / `--root=` > `RW_ROOT` > 若 exe 同目录存在 `installed.flag` 则 `%LOCALAPPDATA%\room-watch`（`LOCALAPPDATA` 缺失/为空回落 exe 目录）> exe 目录（便携模式）。
- 安装模式（`installed.flag` 且 root 为 `<LOCALAPPDATA>\room-watch`）首次生成的 `config.yaml` 会把模板里 `models/` 前缀替换为 `<安装目录>/models/` 绝对路径；`data/`、`var/` 仍相对数据根；便携模式保持相对 `models/`。
- 新后端命令：`list_cameras`（spawn 同目录 `rw-media-cli probe --list --json`，解析最后一行 JSON）、`probe_camera(device)`（抓 1 帧到 `<root>/var/state/probe_camera.jpg`，返回绝对路径）、`enroll_owner({name,image_path,use_camera,device})`（包装 `rw-vision-cli enroll --kind owner --store <root>/data/identity/templates.json --config <root>/config.yaml`，同目录有 `models/` 时加 `--models-dir`；摄像头模式写 `var/state/enroll_shot.jpg`）。asset 协议 scope 另放行 `<root>/var/state`，lib 白名单仅允许 `probe_*.jpg` 与 `enroll_shot.jpg`。
- `rw-media-cli probe --list [--json]`：仅枚举 dshow 设备，不抓帧、不要求有设备。`--json` 单行 UTF-8 JSON：成功 `{"ok":true,"videos":[...],"audios":[...]}`（exit 0）；失败 `{"ok":false,"error":"..."}`（exit 2）。
- 配置 `ui.onboarded`（默认 false；设置写入 `config.local.yaml` 的 `ui.onboarded`）。非 `RW_UI_SELFTEST` 且 `ui.onboarded=false` 时前端自动打开 5 步使用指导向导；设置页「系统 → 重新打开使用指导」与概览空态入口可重开；`ui_ready` payload 的 `data.onboarded` 反映当前值。

## 安装版与安装器构建（F2b，NSIS）

```powershell
# 在仓库根或任意位置（PowerShell 5.1 或 7 均可）：
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-installer.ps1
# 可附带参数：-Version 0.2.2  -Stage <stage 目录>  -NsisDir <含 makensis.exe 的目录>  -OutFile <setup.exe>  -SkipChecks
```

- 工具链：NSIS 3.11 便携版（SourceForge `nsis-3.11.zip`）解压到 `D:\Rust\nsis`；只用 `makensis.exe`，不装系统组件、不需要管理员。
- `build-installer.ps1`（PS 5.1 兼容）：校验 stage 存在且恰含 18 个文件、无 `config.local.yaml/data/var/installed.flag`；调 `makensis.exe /DVERSION=<ver> /DSTAGE=<stage> /DOUTFILE=<%TEMP% 下 ASCII 临时路径> /DAPP_SIZE_KB=<kb>` 编译 `rw\scripts\installer\room-watch.nsi`，成功后 `Move-Item` 到 `dist\` 并写 `dist\room-watch-0.2.2-setup.exe.sha256`（`<hash>  <文件名>`）；失败回显 makensis 输出尾行并退出 1。
- `room-watch.nsi`：UTF-8 带 BOM、`Unicode true`、MUI2 `SimpChinese`、`RequestExecutionLevel user`、LZMA 固实压缩。页面 Welcome → Directory（默认 `%LOCALAPPDATA%\Programs\room-watch`，`InstallDirRegKey HKCU Software\room-watch InstallDir` 记住上次目录供升级）→ Components（`主程序` 必装 + `创建桌面快捷方式` 可选默认不勾）→ InstFiles → Finish（`运行 room-watch` 勾选框）。
- 安装逻辑：创建目录 + 写探针文件校验可写，失败弹错误并 `Abort`（退出码 2）；升级时若 `$INSTDIR\rw-app.exe` 存在，则用 PowerShell `Get-Process` 按**可执行文件路径**过滤，仅当 `rw-app.exe` / `rw-agent-cli.exe` 的路径位于 `$INSTDIR` 下才算「正在运行」（其他目录的便携版不会被误判/误杀）→ 交互询问「自动关闭后继续安装？」，IDOK 则只结束这些路径匹配的进程后继续，IDCANCEL `Abort`；静默安装直接结束它们后继续；拷贝 `${STAGE}\*.*` 递归（保留 `models/`，不删安装目录里未知文件）；写 `installed.flag`（`installed=1`）；写 HKCU `Software\room-watch` 与 `Software\Microsoft\Windows\CurrentVersion\Uninstall\room-watch`（`SetRegView 64`，含 `DisplayName/DisplayVersion/Publisher/InstallLocation/DisplayIcon/UninstallString/QuietUninstallString/NoModify/NoRepair/EstimatedSize`）；`WriteUninstaller $INSTDIR\uninstall.exe`；开始菜单 `$SMPROGRAMS\room-watch\room-watch.lnk`。
- 卸载器：若检测到 `$INSTDIR` 下的进程在运行则仅结束这些进程（同样路径过滤）；关闭自启（`rw-aux-cli.exe autostart --disable --json`，存在时静默忽略失败）；删快捷方式、`installed.flag`、`uninstall.exe`、6 个 exe、3 个 dll、`ffmpeg.exe`、`config.yaml`、`sha256.txt`、`使用说明.md`、`models` 下 5 个 onnx 后 `RMDir` 空的 `models` 与 `$INSTDIR`（**不** `RMDir /r $INSTDIR`）；删 HKCU 两个注册表键；询问是否同时删除 `%LOCALAPPDATA%\room-watch` 用户数据（`MB_YESNO|MB_DEFBUTTON2`，默认否；`IfSilent` 跳过询问直接保留）。
- 静默用法：`room-watch-0.2.2-setup.exe /S /D=D:\room-watch`（`/D=` 最后、不带引号）；`<安装目录>\uninstall.exe /S`（保留用户数据）。
- 手动编译：`D:\Rust\nsis\makensis.exe /DVERSION=0.2.2 /DSTAGE=<stage 绝对路径> /DOUTFILE=<ASCII 输出路径> scripts\installer\room-watch.nsi`（注意：脚本含中文字面量，`room-watch.nsi` 必须保持 UTF-8 带 BOM）。
- 已知限制：无代码签名（SmartScreen 提示未知发布者）；无自动更新；交互页面（Directory 改目录、Components、Finish 运行勾选、运行中提示框）逻辑经审阅并以静默等价路径验证，未做自动化点击。

## 相关记录

- 开发过程中的方案、交接记录与各批回执（`work/` 目录）属于开发工作区文档，不随本仓库分发。
