//! rw-media-cli：probe / detect / gate / record（详见 README）。
//! 所有子命令支持 `--config PATH`（沿用旧 config.yaml 的 camera/gate/detector/snapshot/record 段，缺省用默认值）。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rw_core::DataPaths;
use rw_media::capture::{self, DeviceSource, Frame, FrameSource};
use rw_media::detector::{self, TriggerTracker, YoloDetector};
use rw_media::gate::{GateConfig, MotionGate};
use rw_media::record::Recorder;
use rw_media::snapshot::{self, LocalStamp};
use rw_media::MediaConfig;

struct Cli {
    tokens: Vec<String>,
}

impl Cli {
    fn has_flag(&self, name: &str) -> bool {
        self.tokens.iter().any(|t| t == name)
    }

    fn flag(&self, name: &str) -> Option<String> {
        let mut i = 0;
        while i < self.tokens.len() {
            if self.tokens[i] == name {
                return Some(self.tokens.get(i + 1).cloned().unwrap_or_default());
            }
            if let Some(rest) = self.tokens[i].strip_prefix(&format!("{name}=")) {
                return Some(rest.to_string());
            }
            i += 1;
        }
        None
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = args.split_first() else {
        usage();
        std::process::exit(2);
    };
    let cli = Cli { tokens: rest.to_vec() };
    let code = match cmd.as_str() {
        "probe" => cmd_probe(&cli),
        "detect" => cmd_detect(&cli),
        "gate" => cmd_gate(&cli),
        "record" => cmd_record(&cli),
        "help" | "--help" | "-h" => {
            usage();
            0
        }
        other => {
            eprintln!("未知子命令: {other}");
            usage();
            2
        }
    };
    std::process::exit(code);
}

fn usage() {
    println!(
        "rw-media-cli <子命令> [选项]\n\
         \n\
         probe  [--list] [--json] [--device N] [--out JPG] [--config PATH]\n\
                枚举 dshow 设备并抓 1 帧存 jpg\n\
                --list 只枚举设备不抓帧；配合 --json 输出单行 UTF-8 JSON：\n\
                成功 {{\"ok\":true,\"videos\":[...],\"audios\":[...]}}（退出码 0）；\n\
                失败 {{\"ok\":false,\"error\":\"...\"}}（退出码 2）\n\
         detect --img FILE [--runs N] [--model PATH] [--config PATH]\n\
                YOLOv8n 推理并打印检测框与耗时\n\
         gate   --images DIR [--threshold N] [--config PATH]\n\
                跑静止门控并输出判定序列摘要\n\
         record --source images:DIR|ffmpeg:FILE [--seconds N] [--out DIR] [--trigger motion|person] [--config PATH]\n\
                跑通「预录 + 触发 + 录制 + 收尾」，输出 jpg/mp4 路径与字节数"
    );
}

fn load_cfg(cli: &Cli) -> Result<MediaConfig, String> {
    match cli.flag("--config") {
        Some(p) if !p.is_empty() => MediaConfig::load(Path::new(&p)),
        _ => Ok(MediaConfig::default()),
    }
}

fn data_root(cli: &Cli) -> PathBuf {
    match cli.flag("--config") {
        Some(p) if !p.is_empty() => DataPaths::from_config_path(Path::new(&p)).root,
        _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

fn resolve_model(raw: &str, cli: &Cli) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if let Ok(dir) = std::env::var("RW_MODELS_DIR") {
        if !dir.trim().is_empty() {
            if let Some(name) = p.file_name() {
                let cand = Path::new(dir.trim()).join(name);
                if cand.exists() {
                    return cand;
                }
            }
        }
    }
    if p.exists() {
        return p.to_path_buf();
    }
    if let Some(cfg) = cli.flag("--config") {
        let base = Path::new(&cfg).parent().unwrap_or_else(|| Path::new("."));
        let cand = base.join(p);
        if cand.exists() {
            return cand;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors().skip(1).take(5) {
            let cand = anc.join("models").join(p.file_name().unwrap_or_default());
            if cand.exists() {
                return cand;
            }
            let cand2 = anc.join(p);
            if cand2.exists() {
                return cand2;
            }
        }
    }
    p.to_path_buf()
}

fn probe_list_err(json_mode: bool, msg: &str, code: i32) -> i32 {
    if json_mode {
        let v = serde_json::json!({ "ok": false, "error": msg });
        match serde_json::to_string(&v) {
            Ok(s) => println!("{s}"),
            Err(_) => println!("{{\"ok\":false,\"error\":\"encode failed\"}}"),
        }
    } else {
        eprintln!("枚举设备失败: {msg}");
    }
    code
}

/// `probe --list [--json]`：仅枚举 dshow 设备，不抓帧、不要求有设备。
/// `--json` 输出单行 UTF-8 JSON：成功 `{"ok":true,"videos":[..],"audios":[..]}`（退出码 0），
/// 失败 `{"ok":false,"error":"..."}`（退出码 2）。
fn cmd_probe_list(cli: &Cli) -> i32 {
    let json_mode = cli.has_flag("--json");
    let cfg = match load_cfg(cli) {
        Ok(c) => c,
        Err(e) => return probe_list_err(json_mode, &format!("配置错误: {e}"), 2),
    };
    let devices = match capture::list_devices(&cfg.record.ffmpeg) {
        Ok(d) => d,
        Err(e) => return probe_list_err(json_mode, &e, 2),
    };
    let videos: Vec<&str> = devices.iter().filter(|d| d.kind == "video").map(|d| d.name.as_str()).collect();
    let audios: Vec<&str> = devices.iter().filter(|d| d.kind == "audio").map(|d| d.name.as_str()).collect();
    if json_mode {
        let v = serde_json::json!({ "ok": true, "videos": videos, "audios": audios });
        match serde_json::to_string(&v) {
            Ok(s) => println!("{s}"),
            Err(_) => return probe_list_err(true, "JSON 编码失败", 2),
        }
    } else {
        println!("视频设备 {} 个:", videos.len());
        for (i, n) in videos.iter().enumerate() {
            println!("  [{}] {}", i, n);
        }
        println!("音频设备 {} 个:", audios.len());
        for (i, n) in audios.iter().enumerate() {
            println!("  [{}] {}", i, n);
        }
    }
    0
}

fn cmd_probe(cli: &Cli) -> i32 {
    if cli.has_flag("--list") {
        return cmd_probe_list(cli);
    }
    let cfg = match load_cfg(cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("配置错误: {e}");
            return 2;
        }
    };
    let ffmpeg = cfg.record.ffmpeg.clone();
    let devices = match capture::list_devices(&ffmpeg) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("枚举设备失败: {e}");
            return 2;
        }
    };
    let videos: Vec<&capture::DeviceInfo> = devices.iter().filter(|d| d.kind == "video").collect();
    let audios: Vec<&capture::DeviceInfo> = devices.iter().filter(|d| d.kind == "audio").collect();
    println!("视频设备 {} 个:", videos.len());
    for (i, d) in videos.iter().enumerate() {
        println!("  [{}] {}", i, d.name);
    }
    println!("音频设备 {} 个:", audios.len());
    for (i, d) in audios.iter().enumerate() {
        println!("  [{}] {}", i, d.name);
    }
    if videos.is_empty() {
        eprintln!("错误: 未发现视频采集设备（检查连接/驱动，或是否被其他程序独占）");
        return 3;
    }
    let dev_arg = cli
        .flag("--device")
        .unwrap_or_else(|| cfg.camera.index.to_string());
    let idx: usize = match dev_arg.parse() {
        Ok(v) => v,
        Err(_) => {
            eprintln!("--device 需要数字索引: {dev_arg}");
            return 2;
        }
    };
    let Some(sel) = videos.get(idx) else {
        eprintln!("错误: 视频设备索引 {idx} 超出范围（共 {} 个）", videos.len());
        return 2;
    };
    let mut src = DeviceSource::new(
        &ffmpeg,
        &sel.name,
        cfg.camera.width,
        cfg.camera.height,
        cfg.camera.fps,
    );
    if let Err(e) = src.open() {
        eprintln!("打不开设备 [{}] {}: {e}", idx, sel.name);
        return 3;
    }
    let timeout =
        Duration::from_millis((cfg.camera.open_timeout_ms + cfg.camera.read_timeout_ms).max(3000));
    let frame = match src.next_frame(timeout) {
        Ok(Some(f)) => f,
        Ok(None) => {
            src.close();
            eprintln!(
                "错误: 设备已打开但 {}ms 内未读到画面（可能被其他程序占用）",
                timeout.as_millis()
            );
            return 3;
        }
        Err(e) => {
            src.close();
            eprintln!("抓帧失败: {e}");
            return 3;
        }
    };
    src.close();
    let out = match cli.flag("--out") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => DataPaths::new(data_root(cli)).var_dir().join("media").join("preview.jpg"),
    };
    match snapshot::write_jpeg(&out, &frame, cfg.snapshot.jpeg_quality) {
        Ok(bytes) => {
            println!(
                "已抓拍 1 帧: {} ({}x{}, {} 字节)",
                out.display(),
                frame.width,
                frame.height,
                bytes
            );
            0
        }
        Err(e) => {
            eprintln!("写图失败: {e}");
            3
        }
    }
}

fn cmd_detect(cli: &Cli) -> i32 {
    let cfg = match load_cfg(cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("配置错误: {e}");
            return 2;
        }
    };
    let Some(img_path) = cli.flag("--img").filter(|s| !s.is_empty()) else {
        eprintln!("detect 需要 --img FILE");
        return 2;
    };
    let runs: usize = cli
        .flag("--runs")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1usize)
        .max(1);
    let img = match image::open(&img_path) {
        Ok(i) => i.to_rgb8(),
        Err(e) => {
            eprintln!("读不到图片 {img_path}: {e}");
            return 2;
        }
    };
    let (w, h) = (img.width() as usize, img.height() as usize);
    let frame = Frame { width: w, height: h, rgb: img.into_raw(), ts_ms: 0 };

    let model_raw = cli
        .flag("--model")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.detector.onnx_model.clone());
    let model = resolve_model(&model_raw, cli);
    let env = match detector::init_environment() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("ORT 初始化失败: {e}");
            return 4;
        }
    };
    let mut det = match YoloDetector::load(
        env,
        &model,
        cfg.detector.imgsz,
        cfg.detector.conf,
        cfg.detector.iou,
        cfg.detector.threads,
    ) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("模型加载失败: {e}");
            return 4;
        }
    };
    let mut times: Vec<f64> = Vec::new();
    let mut last = Vec::new();
    for i in 0..runs {
        let t0 = Instant::now();
        last = match det.detect(&frame) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("推理失败: {e}");
                return 4;
            }
        };
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        times.push(ms);
        println!("run {:>2}: {:.1} ms, person={}", i + 1, ms, last.len());
    }
    let avg = times.iter().sum::<f64>() / times.len() as f64;
    let min = times.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = times.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    println!(
        "model={} imgsz={} conf={} iou={} runs={}",
        model.display(),
        cfg.detector.imgsz,
        cfg.detector.conf,
        cfg.detector.iou,
        runs
    );
    println!("avg={:.1} ms min={:.1} ms max={:.1} ms", avg, min, max);
    for d in &last {
        println!(
            "  box ({:.1},{:.1})-({:.1},{:.1}) conf={:.2}",
            d.x1, d.y1, d.x2, d.y2, d.conf
        );
    }
    0
}

fn cmd_gate(cli: &Cli) -> i32 {
    let cfg = match load_cfg(cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("配置错误: {e}");
            return 2;
        }
    };
    let Some(dir) = cli.flag("--images").filter(|s| !s.is_empty()) else {
        eprintln!("gate 需要 --images DIR");
        return 2;
    };
    let files = match capture::list_image_files(Path::new(&dir)) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let mut gate_cfg: GateConfig = cfg.gate.clone();
    if let Some(t) = cli.flag("--threshold").and_then(|s| s.parse::<i32>().ok()) {
        gate_cfg.diff_threshold = t;
    }
    let mut gate = MotionGate::new(gate_cfg);
    let interval = 1.0 / cfg.camera.fps.max(1) as f64;
    let mut seq = String::new();
    for (i, f) in files.iter().enumerate() {
        let img = match image::open(f) {
            Ok(i) => i.to_rgb8(),
            Err(e) => {
                eprintln!("读不到图片 {}: {e}", f.display());
                return 2;
            }
        };
        let frame = Frame {
            width: img.width() as usize,
            height: img.height() as usize,
            rgb: img.into_raw(),
            ts_ms: (i as f64 * interval * 1000.0) as u64,
        };
        let infer = gate.should_infer(&frame, i as f64 * interval, false);
        seq.push(if infer { 'I' } else { '.' });
    }
    let st = gate.stats();
    println!(
        "frames={} seq={} inferred={} skipped={} motion_hits={} skip_ratio={:.3}",
        files.len(),
        seq,
        st.inferred,
        st.skipped,
        st.motion_hits,
        st.skip_ratio
    );
    0
}

fn cmd_record(cli: &Cli) -> i32 {
    let cfg = match load_cfg(cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("配置错误: {e}");
            return 2;
        }
    };
    let Some(source_spec) = cli.flag("--source").filter(|s| !s.is_empty()) else {
        eprintln!("record 需要 --source images:DIR 或 ffmpeg:FILE");
        return 2;
    };
    let seconds: f64 = cli
        .flag("--seconds")
        .and_then(|s| s.parse().ok())
        .unwrap_or(5.0f64)
        .max(0.1);
    let trigger = cli
        .flag("--trigger")
        .unwrap_or_else(|| "motion".to_string());
    if !matches!(trigger.as_str(), "motion" | "person" | "auto") {
        eprintln!("未知 --trigger: {trigger}（可选 motion | person）");
        return 2;
    }
    let captures_root = match cli.flag("--out") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => DataPaths::new(data_root(cli)).captures_dir(),
    };
    let mut source = match capture::open_source(&source_spec, &cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("打开采集源失败: {e}");
            return 2;
        }
    };
    if let Err(e) = source.open() {
        eprintln!("打开采集源失败: {e}");
        return 2;
    }

    let mut gate = MotionGate::new(cfg.gate.clone());
    let mut tracker = TriggerTracker::new(cfg.detector.trigger_frames);
    let mut detector: Option<YoloDetector> = None;
    if trigger == "person" {
        let model = resolve_model(&cfg.detector.onnx_model, cli);
        let env = match detector::init_environment() {
            Ok(e) => e,
            Err(e) => {
                eprintln!("ORT 初始化失败: {e}");
                source.close();
                return 4;
            }
        };
        match YoloDetector::load(
            env,
            &model,
            cfg.detector.imgsz,
            cfg.detector.conf,
            cfg.detector.iou,
            cfg.detector.threads,
        ) {
            Ok(d) => detector = Some(d),
            Err(e) => {
                eprintln!("模型加载失败: {e}");
                source.close();
                return 4;
            }
        }
    }

    let mut recorder = Recorder::new(cfg.record.clone());
    let stamp = LocalStamp::now();
    let jpg_path = snapshot::snapshot_path(&captures_root, &stamp);
    let mp4_path = snapshot::video_path_for(&jpg_path);
    let mut triggered = false;
    let mut record_start_ms = 0u64;
    let mut snapshot_bytes: Option<u64> = None;
    let mut frames_read = 0u64;
    let timeout = Duration::from_millis(cfg.camera.read_timeout_ms.max(2000));

    loop {
        let frame = match source.next_frame(timeout) {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                eprintln!("读帧失败: {e}");
                source.close();
                recorder.shutdown();
                return 3;
            }
        };
        frames_read += 1;
        let ts = frame.ts_ms;
        recorder.observe(&frame, ts);

        if !triggered {
            let hit = if trigger == "person" {
                let dets = match detector.as_mut().expect("person 模式已加载检测器").detect(&frame) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("检测失败: {e}");
                        source.close();
                        recorder.shutdown();
                        return 4;
                    }
                };
                tracker.observe(!dets.is_empty())
            } else {
                gate.should_infer(&frame, ts as f64 / 1000.0, false);
                gate.last_moved()
            };
            if hit {
                triggered = true;
                match snapshot::write_jpeg(&jpg_path, &frame, cfg.snapshot.jpeg_quality) {
                    Ok(bytes) => snapshot_bytes = Some(bytes),
                    Err(e) => {
                        eprintln!("抓拍失败: {e}");
                        source.close();
                        recorder.shutdown();
                        return 3;
                    }
                }
                match recorder.start(&mp4_path, ts) {
                    Ok(p) => {
                        record_start_ms = ts;
                        println!(
                            "已触发: {} (encoder={})",
                            p.display(),
                            recorder.selected_encoder().unwrap_or("?")
                        );
                    }
                    Err(e) => {
                        eprintln!("开始录像失败: {e}");
                        source.close();
                        return 4;
                    }
                }
            }
        } else if recorder.recording() && ts.saturating_sub(record_start_ms) >= (seconds * 1000.0) as u64 {
            break;
        }
    }

    source.close();
    if !triggered {
        recorder.shutdown();
        eprintln!(
            "未触发：读取 {} 帧未满足触发条件（trigger={}）；可用 --trigger motion 或更换素材",
            frames_read, trigger
        );
        return 3;
    }
    if recorder.recording() {
        match recorder.stop("cli_record") {
            Ok(out) => {
                println!("jpg={} bytes={}", jpg_path.display(), snapshot_bytes.unwrap_or(0));
                println!(
                    "mp4={} bytes={} encoder={} frames_written={} dropped={}",
                    out.path.display(),
                    out.bytes,
                    out.encoder,
                    out.written,
                    out.dropped
                );
                println!("frames_read={} record_seconds_limit={:.1}", frames_read, seconds);
                0
            }
            Err(e) => {
                eprintln!("{e}");
                4
            }
        }
    } else {
        eprintln!("录像意外未处于录制状态");
        4
    }
}
