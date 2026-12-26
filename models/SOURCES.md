# 模型与运行时来源（models/ · ONNX Runtime 由运行环境提供）

> 用户已确认本项目**不商用**。InsightFace 公开发布的预训练模型仅限非商业研究用途，
> 本项目按此许可使用，并在此记录来源与 SHA-256，便于审计与复核。

## InsightFace 官方模型包（v0.7 release）

| 包 | 包 SHA-256 | 解出的文件（放到 `models/`） | 文件大小 | 文件 SHA-256 | 用途 |
|---|---|---|---|---|---|
| `buffalo_l.zip` | `80ffe37d8a5940d59a7384c201a2a38d4741f2f3c51eef46ebb28218a7b0ca2f` | `det_10g.onnx` | 16.1 MB | `5838f7fe053675b1c7a08b633df49e7af5495cee0493c7dcf6697200b85b5b91` | 默认档人脸检测（SCRFD-10G，5 关键点） |
| `buffalo_l.zip` | 同上 | `w600k_r50.onnx` | 166.3 MB | `4c06341c33c2ca1f86781dab0e829f88ad5b64be9fba56e56bc9ebdefc619e43` | 默认档人脸识别（ArcFace R50，512 维） |
| `buffalo_sc.zip` | `57d31b56b6ffa911c8a73cfc1707c73cab76efe7f13b675a05223bf42de47c72` | `det_500m.onnx` | 2.4 MB | `5e4447f50245bbd7966bd6c0fa52938c61474a04ec7def48753668a9d8b4ea3a` | 轻量档人脸检测（SCRFD-500M） |
| `buffalo_sc.zip` | 同上 | `w600k_mbf.onnx` | 13.0 MB | `9cc6e4a75f0e2bf0b1aed94578f144d15175f357bdc05e815e5c4a02b319eb4f` | 轻量档人脸识别（ArcFace MBF，512 维） |

下载地址：
- https://github.com/deepinsight/insightface/releases/download/v0.7/buffalo_l.zip
- https://github.com/deepinsight/insightface/releases/download/v0.7/buffalo_sc.zip

许可说明：代码 MIT；发布的预训练模型为 InsightFace 官方声明的研究用途（非商用）。来源页面：
https://github.com/deepinsight/insightface/tree/master/model_zoo

## ONNX Runtime（推理运行时，MIT 许可）

| 项 | 值 |
|---|---|
| 版本 | 1.31.0（win-x64） |
| 包 | `onnxruntime-win-x64-1.31.0.zip`（79.0 MB，SHA-256 前 16 位 `3958d8a449841606`） |
| 位置 | `D:\Rust\onnxruntime\onnxruntime.dll`（17 MB） |
| 使用方式 | `ort` crate 开 `load-dynamic`，运行时把 `onnxruntime.dll` 放到 exe 同目录或用 `ORT_DYLIB_PATH` 指定 |

## 工具链记录（2026-12-25 安装，D 盘用户级）

- `D:\Rust\rustup`、`D:\Rust\cargo`（rustup 1.29.4，rustc/cargo 1.101.0，默认主机 `x86_64-pc-windows-gnu`）
- `D:\Rust\mingw64`（WinLibs gcc 16.2.0 UCRT POSIX 16.2.0-14.0.0-r3），供 `cc` crate 编译 C 依赖（如 bundled sqlite）
- 用户级环境变量：`RUSTUP_HOME=D:\Rust\rustup`、`CARGO_HOME=D:\Rust\cargo`、用户 PATH 含 `D:\Rust\cargo\bin` 与 `D:\Rust\mingw64\bin`
- 说明：本机没有 MSVC Build Tools（且当前非管理员），故用 GNU 工具链；`ort` 不能用 `download-binaries`（仅 msvc 目标有预编译包），统一走 `load-dynamic` + 上面的 `onnxruntime.dll`\n\n## YOLOv8n 人体检测模型（`models/yolov8n.onnx`）

| 项 | 值 |
|---|---|
| 文件 | `yolov8n.onnx`（沿用早期 Python 版的 `models/yolov8n.onnx`，源文件未改） |
| 大小 | 12824061 字节（约 12.2 MB） |
| SHA-256 | `fb662d958f94f4cd76e4b4c7dcaa1bbc50bc063869e7b9b6715a08271f994788` |
| 来源 | Ultralytics YOLOv8n（COCO 80 类，640 输入，opset 12 导出） |
| 许可 | AGPL-3.0（Ultralytics 官方许可）；本项目不商用、继续 AGPL-3.0 开源，主许可证一致 |
| 用途 | rw-media 人形检测（只取 person 类 = class 0） |
