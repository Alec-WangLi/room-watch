//! 采集源：真实摄像头（ffmpeg dshow）/ 离线图片目录 / 离线视频文件（ffmpeg 解码管道）。
//!
//! 选型说明（详见 README）：本机已有 ffmpeg 9.0 且实测可枚举/读取 dshow 设备；
//! nokhwa 需要额外抓取并编译整套 windows 绑定依赖树，本次预算内未尝试编译；
//! `FrameSource` trait 保持隔离，后续可换成 Media Foundation / nokhwa 实现而不影响上层。
//!
//! 摄像头同一时刻只能被一个进程占用（旧版 F.1）：设备打不开或读不到帧时，
//! `next_frame` 会带着 ffmpeg stderr 尾部返回明确错误，调用方报错后可以重新 open。

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::MediaConfig;

#[derive(Debug, Clone)]
pub struct Frame {
    pub rgb: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub ts_ms: u64,
}

#[derive(Debug, Clone)]
pub struct CameraConfig {
    pub index: usize,
    pub source: Option<String>,
    pub width: usize,
    pub height: usize,
    pub fps: usize,
    pub open_timeout_ms: u64,
    pub read_timeout_ms: u64,
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            index: 0,
            source: None,
            width: 1280,
            height: 720,
            fps: 10,
            open_timeout_ms: 5000,
            read_timeout_ms: 5000,
        }
    }
}

pub trait FrameSource {
    fn open(&mut self) -> Result<(), String>;
    /// 取下一帧；超时返回 Ok(None)，源正常播完返回 Ok(None)，异常返回 Err(明确原因)。
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, String>;
    fn close(&mut self);
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 按文件名排序读取目录下的 jpg/jpeg/png。
pub fn list_image_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("读取图片目录失败 {}: {e}", dir.display()))?;
    let mut files: Vec<PathBuf> = Vec::new();
    for ent in rd {
        let ent = ent.map_err(|e| format!("遍历图片目录失败 {}: {e}", dir.display()))?;
        let p = ent.path();
        if p.is_file() {
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
            if matches!(ext.as_str(), "jpg" | "jpeg" | "png") {
                files.push(p);
            }
        }
    }
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    if files.is_empty() {
        return Err(format!("目录里没有 jpg/png 图片: {}", dir.display()));
    }
    Ok(files)
}

// ---------- 图片目录源 ----------

pub struct ImageDirSource {
    dir: PathBuf,
    files: Vec<PathBuf>,
    idx: usize,
    interval_ms: u64,
    started_ms: u64,
}

impl ImageDirSource {
    pub fn new(dir: PathBuf, fps: usize) -> Self {
        let interval_ms = (1000 / fps.max(1) as u64).max(1);
        Self { dir, files: Vec::new(), idx: 0, interval_ms, started_ms: 0 }
    }
}

impl FrameSource for ImageDirSource {
    fn open(&mut self) -> Result<(), String> {
        self.files = list_image_files(&self.dir)?;
        self.idx = 0;
        self.started_ms = now_ms();
        Ok(())
    }

    fn next_frame(&mut self, _timeout: Duration) -> Result<Option<Frame>, String> {
        if self.idx >= self.files.len() {
            return Ok(None);
        }
        let path = &self.files[self.idx];
        let img = image::open(path)
            .map_err(|e| format!("读取图片失败 {}: {e}", path.display()))?
            .to_rgb8();
        let ts_ms = self.started_ms + self.idx as u64 * self.interval_ms;
        self.idx += 1;
        Ok(Some(Frame {
            width: img.width() as usize,
            height: img.height() as usize,
            rgb: img.into_raw(),
            ts_ms,
        }))
    }

    fn close(&mut self) {}
}

// ---------- 设备枚举（ffmpeg dshow） ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub kind: String,
}

pub fn parse_dshow_devices(stderr_text: &str) -> Vec<DeviceInfo> {
    let mut devices = Vec::new();
    for line in stderr_text.lines() {
        let kind = if line.contains("(video)") {
            "video"
        } else if line.contains("(audio)") {
            "audio"
        } else {
            continue;
        };
        let Some(start) = line.find('"') else { continue };
        let rest = &line[start + 1..];
        let Some(end) = rest.find('"') else { continue };
        let name = rest[..end].to_string();
        if name.is_empty() {
            continue;
        }
        devices.push(DeviceInfo { name, kind: kind.to_string() });
    }
    devices
}

/// 用 `ffmpeg -list_devices true -f dshow -i dummy` 枚举 dshow 设备（ffmpeg 退出码非零属正常）。
pub fn list_devices(ffmpeg: &str) -> Result<Vec<DeviceInfo>, String> {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"])
        .output()
        .map_err(|e| format!("无法运行 ffmpeg（{ffmpeg}）枚举设备: {e}"))?;
    let text = String::from_utf8_lossy(&out.stderr);
    Ok(parse_dshow_devices(&text))
}

// ---------- ffmpeg 原始 RGB 管道（设备/文件共用） ----------

struct PipeState {
    child: Child,
    rx: Receiver<Vec<u8>>,
    stderr: Arc<Mutex<String>>,
    _threads: Vec<JoinHandle<()>>,
}

impl PipeState {
    fn next_frame(&mut self, width: usize, height: usize, timeout: Duration) -> Result<Option<Frame>, String> {
        use std::sync::mpsc::RecvTimeoutError;
        match self.rx.recv_timeout(timeout) {
            Ok(buf) => Ok(Some(Frame { rgb: buf, width, height, ts_ms: now_ms() })),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                let status = wait_short(&mut self.child, Duration::from_millis(500));
                let err = self.stderr.lock().map(|s| s.trim().to_string()).unwrap_or_default();
                match status {
                    Some(st) if st.success() => Ok(None),
                    Some(st) => Err(format!("ffmpeg 退出（{st}）: {}", tail_chars(&err, 400))),
                    None => Err(format!("ffmpeg 无输出且未退出: {}", tail_chars(&err, 400))),
                }
            }
        }
    }
}

impl Drop for PipeState {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_short(child: &mut Child, t: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + t;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

fn tail_chars(s: &str, n: usize) -> String {
    let total = s.chars().count();
    if total <= n {
        s.to_string()
    } else {
        s.chars().skip(total - n).collect()
    }
}

fn spawn_ffmpeg_pipe(program: &str, args: &[String], width: usize, height: usize) -> Result<PipeState, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("无法启动 ffmpeg（{program}）: {e}"))?;
    let stdout = child.stdout.take().ok_or_else(|| "ffmpeg stdout 不可用".to_string())?;
    let stderr = child.stderr.take().ok_or_else(|| "ffmpeg stderr 不可用".to_string())?;

    let err_buf = Arc::new(Mutex::new(String::new()));
    let err_clone = err_buf.clone();
    let err_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Ok(mut g) = err_clone.lock() {
                        g.push_str(&line);
                        if g.len() > 4096 {
                            let cut = g.len() - 4096;
                            g.drain(0..cut);
                        }
                    }
                }
            }
        }
    });

    let frame_bytes = width * height * 3;
    // 有界通道：消费慢时反压到 ffmpeg 管道，避免离线文件源把整段视频读进内存
    let (tx, rx) = sync_channel::<Vec<u8>>(4);
    let out_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut buf = vec![0u8; frame_bytes];
            match reader.read_exact(&mut buf) {
                Ok(()) => {
                    if tx.send(buf).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    Ok(PipeState { child, rx, stderr: err_buf, _threads: vec![err_thread, out_thread] })
}

// ---------- 真实摄像头（dshow） ----------

pub struct DeviceSource {
    ffmpeg: String,
    name: String,
    width: usize,
    height: usize,
    fps: usize,
    actual: Option<(usize, usize)>,
    state: Option<PipeState>,
}

impl DeviceSource {
    pub fn new(ffmpeg: &str, name: &str, width: usize, height: usize, fps: usize) -> Self {
        Self {
            ffmpeg: ffmpeg.to_string(),
            name: name.to_string(),
            width,
            height,
            fps: fps.max(1),
            actual: None,
            state: None,
        }
    }
}

impl FrameSource for DeviceSource {
    fn open(&mut self) -> Result<(), String> {
        // 偶数尺寸：yuv420p 编码需要
        let w = self.width - (self.width % 2);
        let h = self.height - (self.height % 2);
        if w < 16 || h < 16 {
            return Err(format!("无效采集尺寸 {}x{}（宽高至少 16 且需为偶数）", self.width, self.height));
        }
        let args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-nostdin".into(),
            "-f".into(),
            "dshow".into(),
            "-rtbufsize".into(),
            "64M".into(),
            "-i".into(),
            format!("video={}", self.name),
            // 不强行指定输入 video_size/framerate（部分摄像头不支持 720p@10 会报
            // "Could not set video options"）；统一在输出端用 scale+r 归一成固定 RGB 帧
            "-vf".into(),
            format!("scale={w}:{h}"),
            "-r".into(),
            self.fps.to_string(),
            "-f".into(),
            "rawvideo".into(),
            "-pix_fmt".into(),
            "rgb24".into(),
            "pipe:1".into(),
        ];
        let state = spawn_ffmpeg_pipe(&self.ffmpeg, &args, w, h)?;
        self.actual = Some((w, h));
        self.state = Some(state);
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, String> {
        let Some(state) = self.state.as_mut() else {
            return Err("设备源尚未打开".to_string());
        };
        let (w, h) = self.actual.ok_or_else(|| "设备源尺寸未确定".to_string())?;
        state.next_frame(w, h, timeout)
    }

    fn close(&mut self) {
        self.state = None;
        self.actual = None;
    }
}

// ---------- 离线视频文件（ffmpeg 解码） ----------

pub struct FfmpegFileSource {
    ffmpeg: String,
    file: PathBuf,
    fps: usize,
    size: Option<(usize, usize)>,
    state: Option<PipeState>,
}

impl FfmpegFileSource {
    pub fn new(ffmpeg: &str, file: PathBuf, fps: usize) -> Self {
        Self { ffmpeg: ffmpeg.to_string(), file, fps: fps.max(1), size: None, state: None }
    }
}

impl FrameSource for FfmpegFileSource {
    fn open(&mut self) -> Result<(), String> {
        if !self.file.exists() {
            return Err(format!("视频文件不存在: {}", self.file.display()));
        }
        let (w, h) = probe_video_size(&self.ffmpeg, &self.file)?;
        let args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-nostdin".into(),
            "-i".into(),
            self.file.to_string_lossy().to_string(),
            "-f".into(),
            "rawvideo".into(),
            "-pix_fmt".into(),
            "rgb24".into(),
            "pipe:1".into(),
        ];
        let state = spawn_ffmpeg_pipe(&self.ffmpeg, &args, w, h)?;
        self.size = Some((w, h));
        self.state = Some(state);
        Ok(())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, String> {
        let Some(state) = self.state.as_mut() else {
            return Err("文件源尚未打开".to_string());
        };
        let (w, h) = self.size.ok_or_else(|| "文件源尺寸未确定".to_string())?;
        state.next_frame(w, h, timeout)
    }

    fn close(&mut self) {
        self.state = None;
        self.size = None;
    }
}

fn sibling_tool(ffmpeg: &str, tool: &str) -> String {
    let p = Path::new(ffmpeg);
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() && p.file_name().is_some() {
            let cand = parent.join(format!("{tool}.exe"));
            if cand.exists() {
                return cand.to_string_lossy().to_string();
            }
        }
    }
    tool.to_string()
}

fn probe_video_size(ffmpeg: &str, file: &Path) -> Result<(usize, usize), String> {
    let ffprobe = sibling_tool(ffmpeg, "ffprobe");
    let out = Command::new(&ffprobe)
        .args([
            "-v", "error", "-select_streams", "v:0",
            "-show_entries", "stream=width,height",
            "-of", "csv=p=0:s=x",
        ])
        .arg(file)
        .output()
        .map_err(|e| format!("无法运行 ffprobe（{ffprobe}）: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffprobe 读取视频信息失败: {}",
            tail_chars(String::from_utf8_lossy(&out.stderr).trim(), 300)
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next().unwrap_or("").trim().to_string();
    let mut parts = line.split('x');
    let w: usize = parts
        .next()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| format!("无法解析视频尺寸: {line:?}"))?;
    let h: usize = parts
        .next()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| format!("无法解析视频尺寸: {line:?}"))?;
    if w == 0 || h == 0 {
        return Err(format!("视频尺寸非法: {line:?}"));
    }
    Ok((w, h))
}

/// 解析采集源：`images:DIR` / `ffmpeg:FILE` / `device:N`（N 为视频设备索引）。
pub fn open_source(spec: &str, cfg: &MediaConfig) -> Result<Box<dyn FrameSource>, String> {
    let (kind, rest) = spec
        .split_once(':')
        .ok_or_else(|| format!("无法识别的采集源（需要 images:DIR / ffmpeg:FILE / device:N）: {spec}"))?;
    match kind {
        "images" => Ok(Box::new(ImageDirSource::new(PathBuf::from(rest), cfg.camera.fps))),
        "ffmpeg" => Ok(Box::new(FfmpegFileSource::new(&cfg.record.ffmpeg, PathBuf::from(rest), cfg.camera.fps))),
        "device" => {
            let idx: usize = rest.parse().map_err(|_| format!("device: 后需要数字索引: {rest}"))?;
            let devices = list_devices(&cfg.record.ffmpeg)?;
            let videos: Vec<DeviceInfo> = devices.into_iter().filter(|d| d.kind == "video").collect();
            let sel = videos
                .get(idx)
                .ok_or_else(|| format!("视频设备索引 {idx} 超出范围（共 {} 个）", videos.len()))?;
            Ok(Box::new(DeviceSource::new(
                &cfg.record.ffmpeg,
                &sel.name,
                cfg.camera.width,
                cfg.camera.height,
                cfg.camera.fps,
            )))
        }
        other => Err(format!("不支持的采集源类型: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_dshow_devices_extracts_video_and_audio() {
        let sample = "[in#0 @ 0x1] \"EMEET SmartCam C60E 4K\" (video)\n\
                      [in#0 @ 0x1]   Alternative name \"@device_pnp_xyz\"\n\
                      [in#0 @ 0x1] \"Camera (NVIDIA Broadcast)\" (video)\n\
                      [in#0 @ 0x1] \"麦克风 (EMEET SmartCam C60E 4K)\" (audio)\n\
                      Error opening input file dummy.\n";
        let devices = parse_dshow_devices(sample);
        assert_eq!(devices.len(), 3);
        assert_eq!(
            devices[0],
            DeviceInfo { name: "EMEET SmartCam C60E 4K".into(), kind: "video".into() }
        );
        assert_eq!(
            devices[1],
            DeviceInfo { name: "Camera (NVIDIA Broadcast)".into(), kind: "video".into() }
        );
        assert_eq!(devices[2].kind, "audio");
        assert_eq!(devices[2].name, "麦克风 (EMEET SmartCam C60E 4K)");
    }
}
