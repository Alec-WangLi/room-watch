# rw-app · room-watch 桌面壳（Tauri 2）

Tauri 2 桌面壳（本机 GNU 工具链，无 MSVC / 无 Windows SDK）：`src/lib.rs` 为可测核心（状态/事件/人物/设置/启停等业务逻辑与 IPC 命令），`src/main.rs` 为命令薄封装；随包默认模板 `default-config.yaml`（叶子键归属由 `tests/config_leaf_keys_contract.rs` 契约测试守护）。五页前端在 `rw/ui`。

## 结构

```
rw/rw-app/
  Cargo.toml         tauri 2 + tauri-build 2（默认开启 custom-protocol）
  build.rs           tauri_build::build()
  tauri.conf.json    窗口 1180×760（最小 960×640），frontendDist=../ui/dist，bundle.active=false
  capabilities/default.json   core:default
  icons/icon.ico     最小合法 ICO（32×32，tauri-build 在 Windows 下强制要求）
  default-config.yaml 随包默认配置模板（0.2.11；只保留真实生效键）
  src/lib.rs         可测核心：状态/事件/人物/设置/启停、更新器（updater.rs：GitHub Releases + 强制 sha256）、自检
  src/main.rs        IPC 命令薄封装 + 窗口入口
  tests/             集成测试（人物/语音、存储路径、一致性、契约测试等）
```

前端在 `rw/ui`（Vite + 原生 TypeScript），`cargo build` 时内嵌 `../ui/dist`，**不是**从磁盘读 dist。

## 构建（Windows / Git Bash，GNU 工具链）

```bash
export PATH="/d/Rust/cargo/bin:/d/Rust/mingw64/bin:$PATH" \
       RUSTUP_HOME='D:\Rust\rustup' CARGO_HOME='D:\Rust\cargo'
cd "C:/Users/Alec/Documents/WorkBuddy Data/room-watch开发/rw/ui" && npm install && npm run build
cd ..
# 关 LTO + 单线程：本机并行/带 LTO 时 rustc 曾 0xc0000005 崩溃，见工作笔记 P3a-progress.md
CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
  cargo build --release -p rw-app -j 1
# 产物：D:/Rust/target/rw/release/rw-app.exe
```

要点/坑：
- 必须存在 `rw/rw-app/icons/icon.ico`，否则 `tauri-build` 报 `` `...icons/icon.ico` not found; required for generating a Windows Resource file ``。
- `rw-app` 的 Cargo feature `default = ["custom-protocol"]` 不能省：tauri 2 的 build.rs 用 `dev = !custom_protocol` 判定，缺省（没有该 feature）时即便 `--release` 也会去连 `devUrl` 而非内嵌 `frontendDist`。
- 需要 `windres.exe`、`dlltool.exe`、`gcc.exe` 在 PATH（`D:/Rust/mingw64/bin` 已有）；WebView2 运行时本机已有（EdgeWebView `158.x/159.x`）。
- 链接阶段仅有一条警告：`ld.exe: .rsrc merge failure: multiple non-default manifests`（tauri 资源与 mingw 默认 manifest 合并冲突），不影响运行，未处理。
- `bundle.active=false`：P3a 不产安装包（P3c 再议）。

## 运行与自检

```bash
# 正常启动（开发机双击或直接执行；Ctrl-C/关窗退出）
D:/Rust/target/rw/release/rw-app.exe

# 自检模式：前端 DOMContentLoaded → invoke('ui_ready') → 写文件 → 约 150ms 后 exit(0)
RW_UI_SELFTEST=1 RW_UI_READY_FILE=D:/Rust/tmp/p3a_check/ui_ready.json \
  D:/Rust/target/rw/release/rw-app.exe
```

| 环境变量 / 参数 | 作用 |
|---|---|
| `RW_UI_READY_FILE` | `ui_ready` 收到 payload 后写到该路径（自动建父目录）；同目录同名 `.log` 追加一行记录。不设则只允许自检退出，不落盘 |
| `RW_UI_SELFTEST=1` | 自检：落盘后约 150ms 调 `app.exit(0)` |
| `--selftest` | 等价于 `RW_UI_SELFTEST=1`（任一即可） |

`ui_ready(payload)` 的 payload 由前端给出：`{ok,title,ua,href,ts}`（当前为 `{"ok":true,"title":"room-watch","ua":"...Edg/159...","href":"http://tauri.localhost/","ts":"..."}`）。

## 前端联调（hot reload，可选）

```bash
cd rw/ui && npm run dev          # http://127.0.0.1:5173
cd .. && CARGO_PROFILE_RELEASE_LTO=false cargo run -p rw-app --no-default-features
```

`--no-default-features` 关掉 `custom-protocol` 后 `devUrl` 才会生效；日常改完前端直接 `npm run build`（约 0.1s）再 `cargo run -p rw-app` 也可（内嵌 dist，无需重编 Rust）。

## 已知限制

- 未验证：无边框/毛玻璃窗口效果、多窗口、`tauri build` 打包（NSIS/MSI）、GNU 下资源编辑（版本信息/图标替换）。
- 未定位：`rustc` 在 LTO/并行下 0xc0000005 崩溃的根因（本轮只用「关 LTO + 单线程」规避）。
