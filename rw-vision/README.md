# rw-vision

room-watch Rust 重写的人脸链路 crate：低光预处理 → 质量门控 → SCRFD 检测 → ArcFace 512 维 → 双阈值匹配 → 陌生人聚类（SQLite）+ 3 次提醒。

## 构建 / 测试（Windows · 本机）

工作区路径含中文，GNU 工具链的 dlltool 无法处理中文路径的 def 文件，target 必须落纯 ASCII 目录：

```
export PATH="/d/Rust/cargo/bin:/d/Rust/mingw64/bin:$PATH"
export RUSTUP_HOME='D:/Rust/rustup' CARGO_HOME='D:/Rust/cargo'
export ORT_DYLIB_PATH='D:/Rust/onnxruntime/onnxruntime.dll'
export CARGO_TARGET_DIR='D:/Rust/target/rw'
cargo test --manifest-path "C:/Users/Alec/Documents/WorkBuddy Data/room-watch开发/rw/Cargo.toml"
```

可选：`cargo run --release --manifest-path ".../rw/Cargo.toml" --bin rw-vision-cli -- bench`

## CLI

- `bench [--img PATH] [--runs N] [--tier full|lite] [--out FILE]`：单帧各阶段耗时（无图则 640×480 暗色合成帧）。
- `eval --dataset DIR --out FILE`：在 `{owner,stranger}/{normal,lowlight}/*.jpg` 上算 FAR/FRR/EER 与阈值表；数据集缺失时写 BLOCKED 报告（不造数，`calibrated_on_real_lowlight=false`）。
- `calibrate --dataset DIR [--out FILE]`：阈值扫描表（0.05 步长）。
- `cluster-eval --dataset DIR --out FILE`：陌生人聚类归并召回 / 错并率（身份键 = 文件名去掉末尾 `_<数字>`；只用 `stranger/*`）。
- `enroll --name NAME --img FILE [--kind owner|known] [--store FILE]`：注册模板（base + 原图光照版 + gamma 0.55/0.75 两个暗光变体）。
- `whoami --img FILE [--store FILE] [--db FILE]`：单帧判定（match / uncertain / stranger），stranger 时写入聚类库并返回 hits / prompt。

公共参数：`--config config.yaml`、`--models-dir DIR`、`--tier full|lite`；环境变量 `ORT_DYLIB_PATH`、`RW_MODELS_DIR`。

## 模块

| 文件 | 职责 |
|---|---|
| `src/prepare.rs` | 低光增强：增益上限 + 自适应 gamma + LAB-L CLAHE(8×8) + 3×3 双边 + 可选 unsharp |
| `src/quality.rs` | 质量门控：det_score / 人脸短边 / Laplacian 方差 / 亮度 / 关键点 yaw·pitch 启发式 / 关键点完整性 |
| `src/align.rs` | 5 点相似变换（最小二乘）+ 双线性采样到 112×112 ArcFace 模板 |
| `src/detect.rs` | SCRFD ONNX 推理（letterbox 640，score/bbox/kps 解码，NMS）；输出原图坐标 bbox + 5 关键点 |
| `src/embed.rs` | ArcFace ONNX 推理（NCHW RGB，(x-127.5)/127.5），L2 归一化 512 维 |
| `src/matcher.rs` | 双阈值三态 `decide`、模板库、多帧 Top-K 聚合 |
| `src/cluster.rs` | SQLite 陌生人聚类：代表向量 max-cosine 归并、质量加权质心、30s 去重、3 次提醒一次、命名/忽略/拉黑/拆分/级联删除 |
| `src/config.rs` | `vision:` YAML 配置（深合并默认值） |
| `src/lib.rs` | 后端替换 trait `VisionBackend`、`OnnxVision` 全链路 `analyze_roi`（增强前后各一版 embedding） |
| `tests/unit.rs` | 离线单测（prepare/quality/align/matcher/cluster/config） |
| `tests/model_smoke.rs` | 真实模型冒烟（缺模型/缺 ORT 时打印 SKIP 跳过） |

## 已知限制
- 性能尚未达到方案 §1 目标（见 `work/notes/P1-progress.md`）。
- 真实评测集未到位，阈值仍为初值，未在真实暗光集上校准。
- 模型许可：InsightFace 预训练模型仅限非商用研究用途；见 `rw/NOTICE` 与 `rw/models/SOURCES.md`。
- 本地 embedding / 人脸图明文存储（DPAPI 加密留待 P2 接 rw-core）。
