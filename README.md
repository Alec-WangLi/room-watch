# room-watch

**Windows 桌面端 · 本地运行的房间进入抓拍与提醒工具**。摄像头对着房间入口，有人进来时先判断「是不是本人」，再决定是悄悄存证，还是把抓拍和录像推给您。

[![release](https://img.shields.io/badge/release-v0.2.10-0a84ff)](https://github.com/Alec-WangLi/room-watch/releases)
[![license](https://img.shields.io/badge/license-AGPL--3.0-30d158)](LICENSE)
[![platform](https://img.shields.io/badge/platform-Windows%20x64-6e6e73)](#系统要求与限制)
[![stack](https://img.shields.io/badge/stack-Rust%20%2B%20Tauri%202-ff9f0a)](Cargo.toml)

![room-watch 概览（深色主题，演示数据）](docs/screenshots/overview-dark.png)

> 上文与下文所有截图均为**合成演示数据**渲染的界面示意，不含任何真实用户影像、姓名或记录。

---

## 这是什么

room-watch 是一个装在自己电脑上的房间看护小工具：把摄像头画面在本地做低光增强与人脸识别，区分**本人 / 家人 / 访客 / 陌生人**，只在需要的时候通过您自己配置的通知渠道提醒您。

- **完全本地运行**：画面分析、人脸模板、抓拍与录像都留在本机磁盘，不依赖任何云服务；只有您配置的通知渠道会收到推送。
- **越用越准**：待辨认的陌生面孔可以在人物页手动标记身份，标记时会把该簇里较清晰的人脸特征追加进该身份的模板（按余弦相似度去重、每个身份有条目上限），当场生效、无需重启。
- **该安静时安静**：本人回房间只留一张抓拍存证、不录像不打扰；其他人进入才会录像并推送。

## 核心能力

| 能力 | 说明 |
|---|---|
| 低光增强 | 亮度归一（增益上限）+ 自适应 gamma + LAB-L CLAHE + 轻量去噪，暗光下的脸也能进识别流程 |
| 本地人脸识别 | SCRFD 人脸检测 + ArcFace 512 维向量匹配，支持 SCRFD-10G/R50（精度档）与 SCRFD-500M/MBF（轻量档） |
| 身份判定 | 本人 / 家人 / 访客 / 陌生人 / 已忽略 / 已拉黑；陌生人按聚类归并，多次出现后提示标记 |
| 抓拍与录像 | 静止门控 + YOLOv8n 人形检测触发；抓拍 JPEG、H264 预录与录像，可在界面回放 |
| **本人不录像** | 本人触发只推送照片存证；**家人 / 访客 / 陌生人 / 拉黑**触发才会录像并推送照片 + 录像 |
| 多种通知渠道 | 企业微信机器人、通用 Webhook、WxPusher、Server酱（`rw-core/src/notify/`），也可选择不推送 |
| 人物页 | 按「全部 / 本人 / 已知 / 待辨认」筛选；标记身份、增强特征、忽略、拉黑、拆分最近一次 |
| 事件 / 相册 / 录像 | 事件表按时间倒序可点击回放；相册按日期翻看抓拍；超时或超容量按最旧优先清理 |
| 设置页 | 监控启停、摄像头、通知凭据（只显示掩码）、识别阈值、存储与录像、语音播报、心跳与自启 |
| 首次向导 | 5 步引导：欢迎 → 摄像头 → 通知 → 本人识别 → 完成；设置页可随时重新打开 |
| 两种形态 | NSIS 安装器（数据固定在 `%LOCALAPPDATA%\room-watch`）与绿色 zip（数据在 exe 同目录） |

## 界面预览

| 深色概览 | 浅色概览 |
|---|---|
| ![深色概览](docs/screenshots/overview-dark.png) | ![浅色概览](docs/screenshots/overview-light.png) |

**概览**：顶部自绘标题栏与状态条（受保护中 / 心跳 / 来源 / 已分析帧数），「最近一次抓拍」卡片（录像与照片入口），今日事件 / 待辨认人物 / 抓拍留存三张统计卡，陌生人标记提醒，以及最近事件列表。深浅两套主题一套切换。

![人物页（深色主题）](docs/screenshots/people-dark.png)

**人物页**：本人与已知访客卡片提供「增强特征」，待辨认的陌生面孔提供「标记身份 / 忽略 / 拉黑」，每个人的出现次数与首见/最近时间都列在卡片上。

![设置页（浅色主题）](docs/screenshots/settings-light.png)

**设置页**：分组标题 + 一行描述，左标签右控件的双列行，自制开关、数字与下拉控件，每组一个「保存」按钮；webhook 等凭据只显示掩码（`key=***`），留空不会覆盖已有值。

> 以上配图为合成演示数据渲染的界面示意（样式取自 0.2.10 的真实界面，非实际运行截图）：角色名只有「本人 / 家人 / 访客 / 陌生人 / 示例成员 A」，时间为 2026-01-01 系列合成时间，摄像头画面为内联 SVG 抽象占位，不含任何真实用户影像、姓名、路径或凭据。

## 快速开始

1. 打开 [Releases](https://github.com/Alec-WangLi/room-watch/releases)，下载 `room-watch-0.2.10-setup.exe`（安装版）或 `room-watch-0.2.10-win-x64.zip`（绿色版）。
2. **安装版**：双击 `setup.exe`。本程序**没有代码签名**，Windows SmartScreen 可能提示「未知发布者」→ 点「更多信息」→「仍要运行」。默认安装到 `%LOCALAPPDATA%\Programs\room-watch`，不需要管理员权限；「创建桌面快捷方式」默认不勾选。
   **绿色版**：解压到纯英文、无空格的目录（例如 `D:\room-watch`），双击 `rw-app.exe`。Windows 10 若缺 WebView2，请先装 Microsoft Edge WebView2 Runtime。
3. 首次启动会打开 **5 步使用指导**：欢迎 → 摄像头（选择设备并测试画面）→ 通知（填企业微信机器人 webhook 或其它渠道）→ 本人识别（用摄像头现场拍一张注册本人）→ 完成。之后在「设置 → 系统 → 重新打开使用指导」可再次进入。
4. 在「设置 → 监控」点「启动监控」。监控由 `rw-agent-cli` 在后台运行；概览页状态条变绿即为「受保护中」。

**数据放在哪里**

- 安装版：程序在安装目录，运行数据固定在 `%LOCALAPPDATA%\room-watch`（`config.yaml`、`config.local.yaml`、`data\`、`var\`）；升级/重装不影响数据。
- 绿色版：数据根 = `rw-app.exe` 所在目录（`--root` / 环境变量 `RW_ROOT` 可覆盖）。
- 卸载时先移除程序与自启项，然后**询问**是否删除 `%LOCALAPPDATA%\room-watch` 中的配置、人物与抓拍，**默认「否」保留**；静默卸载同样保留。

完整用法（摄像头设置、通知配置、数据目录、常见问题、第三方组件来源）见 [`scripts/USAGE.md`](scripts/USAGE.md)，打包时会作为 `使用说明.md` 一并放进发布包。

## 隐私与安全

- **画面不外出**：抓拍、录像、人脸特征向量全部保存在本机数据目录；界面上不显示、日志里不记录凭据。
- **只有通知会联网**：仅向您自己配置的渠道（企业微信机器人 / Webhook / WxPusher / Server酱）发送当次抓拍与录像；设置页的「测试通知」默认只预览、不联网，真正发送前需要二次确认。
- **人脸模板**：`data/identity/templates.json`，只存 512 维向量与称呼，不存原图。
- **配置与凭据**：`config.yaml` 是默认模板（随包生成），界面保存的本机设置与 webhook、令牌等凭据只写入 `config.local.yaml`；仓库内**不含** `config.local.yaml`、`data/`、`var/`、任何真实抓拍或日志。
- **仓库不含任何真实数据**：README 与 `docs/screenshots/` 中的配图全部由合成演示数据渲染，摄像头画面为抽象占位图形，无真人照片、无真实房间画面、无真实用户名与时间戳。
- **开机自启**只写当前用户（HKCU）启动项，不装系统服务、不需要管理员。

## 系统要求与限制

- **系统**：Windows 10 / 11 x64（Windows only），需要 WebView2 运行时（Win11 自带），以及随包分发的 `ffmpeg.exe` 与 `onnxruntime.dll`。
- **无代码签名**：SmartScreen 会提示未知发布者；安装器、卸载器均以当前用户权限运行。
- **无自动更新**：升级方式是下载新版安装包覆盖安装，数据与快捷方式保留。
- **非商用**：项目以 AGPL-3.0 发布；人脸识别所用 InsightFace 预训练模型按官方声明仅限**非商业研究用途**，详见 [`NOTICE`](NOTICE) 与 [`models/SOURCES.md`](models/SOURCES.md)。
- 单机单人使用：没有账号体系、没有多机同步、没有 Web 远程访问。

## 从源码构建

环境：Rust 工具链（1.8x 以上）、Node.js（构建前端）、可选的 GNU 工具链（无 MSVC 时用 `x86_64-pc-windows-gnu`）。以下路径均为占位符，按自己的工具链位置替换：

```bash
export RUSTUP_HOME='<rustup_home>'      # 例如 D:\rust\rustup
export CARGO_HOME='<cargo_home>'        # 例如 D:\rust\cargo
export PATH="<cargo_home>/bin:<mingw>/bin:$PATH"
export ORT_DYLIB_PATH='<path/to/onnxruntime.dll>'
# 以下 cargo 命令都在仓库根目录（含 Cargo.toml 的目录）执行
```

**模型不入库**：`models/*.onnx`（人脸检测/识别 + 人体检测，约 211 MB）不随仓库分发，请按 [`models/SOURCES.md`](models/SOURCES.md) 记录的文件名、大小与 SHA-256 自行下载到 `models/`。`onnxruntime.dll` 走 `ort` 的 `load-dynamic`：运行时放在 exe 同目录或用 `ORT_DYLIB_PATH` 指定。

```bash
# 前端（产物 ui/dist 被 rw-app 内嵌）
cd ui && npm install && npm run build && cd ..

# 全工作区测试
cargo test

# 桌面壳 release 构建：必须关闭 LTO、限制并行，否则 rustc 可能 0xc0000005（根因未完全隔离）
CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
  cargo build --release -p rw-app -j 1
```

前端改动后需重新 `npm run build` 再重新链接 `rw-app`。

## 测试

- `cargo test`：全工作区单测 + 集成测试（需设置 `ORT_DYLIB_PATH`）。
- `rw-app` 的历史 demo 集成测试需要额外环境变量（如 `RW_P3C_DEMO_SRC`），未设置时自动跳过。
- 通知、模型推理、录像编码等外部依赖均通过可注入的 `Transport` / 测试夹具隔离，单测不联网、不依赖真实摄像头。
- 前端目前没有自动化测试，靠 `rw-app` 的界面自检与手工验证。

## 打包与安装器

```powershell
# 绿色版：自动 npm run build + 两次 cargo build + 拷模型/ORT/ffmpeg/默认配置/说明 + sha256 + zip
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-dist.ps1
# 可附带参数：-FFmpegPath <ffmpeg.exe>  -OrtDir <onnxruntime.dll 目录>  -SkipBuild  -SkipZip

# NSIS 安装器：基于上面 stage 目录编译 setup.exe 并写 .sha256
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-installer.ps1
# 可附带参数：-Version 0.2.10  -Stage <stage 目录>  -NsisDir <含 makensis.exe 的目录>  -OutFile <setup.exe>  -SkipChecks
```

要点与踩坑（细节见脚本注释与 [`scripts/USAGE.md`](scripts/USAGE.md)）：

- 产物写到仓库**上一级**目录 `dist/`：`room-watch-0.2.10-win-x64/` 目录（约 530 MB，其中 `ffmpeg.exe` 约 222 MB）+ 同名 zip（约 310 MB）+ `room-watch-0.2.10-setup.exe`（约 275 MB）。
- `rw-app` release 构建必须带 `CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16` 与 `-j 1`，否则可能崩溃（0xc0000005）。
- `scripts/installer/room-watch.nsi` 含中文字面量，**必须保持 UTF-8 带 BOM**；`makensis` 用便携版即可，无需安装系统组件、无需管理员。
- 静默安装：`room-watch-0.2.10-setup.exe /S /D=D:\room-watch`（`/D=` 必须是最后一个参数且不带引号）；静默卸载：`<安装目录>\uninstall.exe /S`（保留用户数据）。
- 卸载器按**可执行文件路径**判断进程归属，只结束安装目录下的 `rw-app.exe` / `rw-agent-cli.exe`，不会误杀别的目录里的绿色版；并且不做 `RMDir /r`，只删自己装进去的文件。
- 仓库不含 `.cargo/config.toml`：若仓库路径含中文导致 GNU `dlltool` 失败，可在本地自行创建并把 `target-dir` 指向工作区外。

## 目录结构

| 路径 | 说明 |
|---|---|
| `rw-core/` | 配置加载（主 YAML + `config.local.yaml` 深合并、相对路径归一）、事件 SQLite、outbox、通知渠道、凭据脱敏、CLI |
| `rw-vision/` | 低光增强 → 质量门控 → SCRFD 检测 → ArcFace 512 维 → 匹配 → 陌生人聚类 + 性能档位 + CLI |
| `rw-media/` | 摄像头/图片/视频采集（ffmpeg）、静止门控、YOLOv8n 人形检测、JPEG 抓拍、H264 预录/录像 + CLI |
| `rw-agent/` | watcher 主循环（media → vision → core → notify）、guardian 守护 + CLI（watch/start/stop/status/guard） |
| `rw-aux/` | SAPI 语音播报、外部心跳 ping、HKCU 自启 + CLI |
| `rw-app/` | Tauri 2 桌面壳：`src/lib.rs`（可测核心：状态/事件/人物/设置/启停）+ `src/main.rs`（命令薄封装）+ `default-config.yaml`（随包默认模板） |
| `ui/` | 前端（原生 TS + Vite，无框架），构建产物 `ui/dist` 被 `rw-app` 内嵌；设计 token 集中在 `ui/src/style.css` |
| `models/` | ONNX 模型（约 211 MB，**不入库**），来源与 SHA-256 见 `models/SOURCES.md` |
| `scripts/` | `build-dist.ps1`（绿色版打包）、`build-installer.ps1` + `installer/room-watch.nsi`（NSIS 安装器）、`USAGE.md`（随包使用说明源文） |
| `docs/screenshots/` | README 用的合成演示截图（由演示数据渲染，不含真实信息） |

数据目录布局（数据根下）：`config.yaml`、`config.local.yaml`、`data/`（事件库、抓拍、录像、`identity/templates.json`）、`var/`（心跳、状态、日志、outbox）。

## 开发说明与致谢

- 界面是原生 TypeScript + Vite，没有前端框架；主题、圆角、字号、控件高度都是 `ui/src/style.css` 里的 token，改色板请只动 `:root[data-theme]` 两块。
- 后端按职责拆成 `rw-core / rw-vision / rw-media / rw-agent / rw-aux / rw-app`，每个 crate 都带 CLI，便于单独排障与脚本化。
- 感谢 [InsightFace](https://github.com/deepinsight/insightface)（SCRFD / ArcFace 预训练模型）、[ONNX Runtime](https://onnxruntime.ai/)、[FFmpeg](https://ffmpeg.org/)、[Tauri](https://tauri.app/)、[Ultralytics YOLOv8n](https://github.com/ultralytics/ultralytics) 等开源项目，具体版本与许可见 `NOTICE`。
- 早期 Python 实现已从 `main` 移除，如需对照见 Git 历史与旧 tag。

## 许可

本项目以 **AGPL-3.0** 发布，见 [`LICENSE`](LICENSE)。请注意：人脸识别所用的 InsightFace 预训练模型按官方声明**仅限非商业研究用途**，因此本项目及随包模型均不可用于商业场景，详见 [`NOTICE`](NOTICE) 与 [`models/SOURCES.md`](models/SOURCES.md)。

---

*README 中的全部截图均由合成演示数据渲染（角色名称为「本人 / 家人 / 访客 / 陌生人 / 示例成员 A」，时间为合成日期，摄像头画面为抽象占位图形），不含任何真实用户影像、姓名、路径或凭据。*
