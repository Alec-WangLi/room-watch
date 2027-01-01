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

// ---------- 流式源（RTSP / 本地循环视频，共用 PipeState） ----------

#[derive(Debug, Clone)]
pub enum StreamSourceMode {
    Rtsp(String),
    LoopFile(PathBuf),
}

pub struct FfmpegStreamSource {
    pub ffmpeg: String,
    pub mode: StreamSourceMode,
    pub width: usize,
    pub height: usize,
    pub fps: usize,
    pub open_timeout: Duration,
    state: Option<PipeState>,
    pending: Option<Frame>,
}

pub type LoopFileSource = FfmpegStreamSource;

fn even_dim(v: usize) -> usize {
    (v - (v % 2)).max(16)
}

impl FfmpegStreamSource {
    pub fn rtsp(ffmpeg: &str, url: &str, width: usize, height: usize, fps: usize, open_timeout: Duration) -> Self {
        Self {
            ffmpeg: ffmpeg.to_string(),
            mode: StreamSourceMode::Rtsp(url.to_string()),
            width: even_dim(width),
            height: even_dim(height),
            fps: fps.max(1),
            open_timeout,
            state: None,
            pending: None,
        }
    }

    pub fn loop_file(ffmpeg: &str, path: PathBuf, width: usize, height: usize, fps: usize, open_timeout: Duration) -> Self {
        Self {
            ffmpeg: ffmpeg.to_string(),
            mode: StreamSourceMode::LoopFile(path),
            width: even_dim(width),
            height: even_dim(height),
            fps: fps.max(1),
            open_timeout,
            state: None,
            pending: None,
        }
    }

    fn describe(&self) -> String {
        match &self.mode {
            StreamSourceMode::Rtsp(url) => format!("RTSP 源 {}", redact_source_text(url)),
            StreamSourceMode::LoopFile(p) => format!("循环本地视频 {}", p.display()),
        }
    }

    fn args(&self) -> Vec<String> {
        match &self.mode {
            StreamSourceMode::Rtsp(url) => rtsp_ffmpeg_args(url, self.width, self.height, self.fps, self.open_timeout),
            StreamSourceMode::LoopFile(p) => loop_file_ffmpeg_args(p, self.width, self.height, self.fps),
        }
    }
}

pub(crate) fn rtsp_ffmpeg_args(url: &str, w: usize, h: usize, fps: usize, open_timeout: Duration) -> Vec<String> {
    let (w, h) = (even_dim(w), even_dim(h));
    let rw_timeout_us = (open_timeout.as_micros().min(u64::MAX as u128) as u64).max(1_000_000);
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-rtsp_transport".into(),
        "tcp".into(),
        "-rw_timeout".into(),
        rw_timeout_us.to_string(),
        "-analyzeduration".into(),
        "1000000".into(),
        "-probesize".into(),
        "1000000".into(),
        "-i".into(),
        url.to_string(),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-vf".into(),
        format!("scale={w}:{h}"),
        "-r".into(),
        fps.max(1).to_string(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgb24".into(),
        "pipe:1".into(),
    ];
    args.shrink_to_fit();
    args
}

pub(crate) fn loop_file_ffmpeg_args(path: &Path, w: usize, h: usize, fps: usize) -> Vec<String> {
    let (w, h) = (even_dim(w), even_dim(h));
    vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-stream_loop".into(),
        "-1".into(),
        "-i".into(),
        path.to_string_lossy().to_string(),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-vf".into(),
        format!("scale={w}:{h}"),
        "-r".into(),
        fps.max(1).to_string(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "rgb24".into(),
        "pipe:1".into(),
    ]
}

impl FrameSource for FfmpegStreamSource {
    fn open(&mut self) -> Result<(), String> {
        self.close();
        let (w, h) = (self.width, self.height);
        let args = self.args();
        let state = spawn_ffmpeg_pipe(&self.ffmpeg, &args, w, h)?;
        self.state = Some(state);
        let first = self.state.as_mut().map(|st| st.next_frame(w, h, self.open_timeout));
        match first {
            Some(Ok(Some(frame))) => {
                self.pending = Some(frame);
                Ok(())
            }
            other => {
                let stderr_tail = self
                    .state
                    .as_ref()
                    .and_then(|st| st.stderr.lock().ok().map(|s| tail_chars(s.trim(), 400)))
                    .unwrap_or_default();
                let stderr_tail = redact_source_text(&stderr_tail);
                let budget_ms = self.open_timeout.as_millis();
                let reason = match other {
                    Some(Ok(None)) => format!("{budget_ms}ms 内未取到首帧（超时或流结束）"),
                    Some(Err(e)) => format!("首帧读取失败（{budget_ms}ms 预算内）: {}", redact_source_text(&e)),
                    _ => format!("{budget_ms}ms 内未取到首帧"),
                };
                self.close();
                Err(format!("{} 打开失败：{}；stderr 尾部: {}", self.describe(), reason, if stderr_tail.is_empty() { "（空）" } else { &stderr_tail }))
            }
        }
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, String> {
        if let Some(f) = self.pending.take() {
            return Ok(Some(f));
        }
        let (w, h) = (self.width, self.height);
        let Some(state) = self.state.as_mut() else {
            return Err("流式源尚未打开或已关闭".to_string());
        };
        state.next_frame(w, h, timeout)
    }

    fn close(&mut self) {
        self.state = None;
        self.pending = None;
    }
}

/// 在自由文本里掩码 URL userinfo 中的密码（`scheme://user:pass@host` → `scheme://user:***@host`）。
pub fn redact_source_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_pos) = rest.find("://") {
        out.push_str(&rest[..scheme_pos + 3]);
        let after = &rest[scheme_pos + 3..];
        let auth_end = after
            .find(|c: char| c == '/' || c.is_whitespace() || c.is_control())
            .unwrap_or(after.len());
        let auth = &after[..auth_end];
        if let Some(at) = auth.rfind('@') {
            let userinfo = &auth[..at];
            if let Some(colon) = userinfo.find(':') {
                out.push_str(&userinfo[..colon]);
                out.push_str(":***@");
            } else {
                out.push_str(userinfo);
                out.push('@');
            }
            out.push_str(&after[at + 1..auth_end]);
        } else {
            out.push_str(&after[..auth_end]);
        }
        rest = &after[auth_end..];
    }
    out.push_str(rest);
    out
}

fn is_video_file_ext(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "mp4" | "mkv" | "avi" | "mov" | "flv" | "wmv" | "ts" | "webm"))
        .unwrap_or(false)
}

/// 判断是否为本地视频裸路径（在 `split_once(':')` 之前判，避免 Windows `C:` 盘符被当成 scheme）。
fn is_local_video_spec(s: &str) -> bool {
    if s.starts_with("images:") || s.starts_with("ffmpeg:") || s.starts_with("device:") {
        return false;
    }
    if s.contains("://") {
        return false;
    }
    // 仅允许无冒号或 Windows 盘符冒号（第 2 字符为 ':'），排除其它 scheme（如 foo:bar.mp4）
    if let Some(colon) = s.find(':') {
        if !(colon == 1 && s.as_bytes().first().map(|b| b.is_ascii_alphabetic()).unwrap_or(false)) {
            return false;
        }
    }
    is_video_file_ext(Path::new(s))
}

/// 解析采集源：`device:N` / `rtsp://...` / `images:DIR` / `ffmpeg:FILE` / 本地视频路径（循环播放）。
/// RTSP 与本地视频路由只构造结构体，不 spawn 进程、不触网；`open()` 时才启动 ffmpeg。
pub fn open_source(spec: &str, cfg: &MediaConfig) -> Result<Box<dyn FrameSource>, String> {
    let s = spec.trim();
    let supported = "支持格式：device:N、rtsp://...、images:DIR、ffmpeg:FILE、本地视频路径（.mp4/.mkv 等）";
    if s.is_empty() {
        return Err(format!("采集源不能为空；{supported}"));
    }
    if is_local_video_spec(s) {
        return Ok(Box::new(FfmpegStreamSource::loop_file(
            &cfg.record.ffmpeg,
            PathBuf::from(s),
            cfg.camera.width,
            cfg.camera.height,
            cfg.camera.fps,
            Duration::from_millis(cfg.camera.open_timeout_ms.max(100)),
        )));
    }
    if s.to_ascii_lowercase().starts_with("rtsp://") {
        let rest = &s["rtsp://".len()..];
        if rest.is_empty() || s.chars().any(|c| c == '\0' || c.is_control()) {
            return Err(format!("无效的 rtsp:// 来源（地址为空或含控制字符）；{supported}"));
        }
        return Ok(Box::new(FfmpegStreamSource::rtsp(
            &cfg.record.ffmpeg,
            s,
            cfg.camera.width,
            cfg.camera.height,
            cfg.camera.fps,
            Duration::from_millis(cfg.camera.open_timeout_ms.max(100)),
        )));
    }
    let (kind, rest) = s
        .split_once(':')
        .ok_or_else(|| format!("无法识别的采集源（{supported}）: {}", redact_source_text(s)))?;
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
        other => Err(format!("不支持的采集源类型: {other}（{supported}）")),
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

    #[test]
    fn open_source_routes_rtsp_and_local_video_paths() {
        let cfg = MediaConfig::default();
        assert!(open_source("rtsp://127.0.0.1:8554/test", &cfg).is_ok(), "rtsp:// 应构造流式源而不报错");
        assert!(open_source("  RTSP://127.0.0.1:8554/test  ", &cfg).is_ok(), "大小写与首尾空白应兼容");
        assert!(open_source("rtsp://", &cfg).is_err(), "空 rtsp 地址应报错");
        let dir = std::env::temp_dir().join(format!("rw-t3-capture-route-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mp4 = dir.join("dummy.mp4");
        std::fs::write(&mp4, b"not real video").unwrap();
        let spec = mp4.to_string_lossy().replace('\\', "/");
        assert!(open_source(&spec, &cfg).is_ok(), "本地 .mp4 裸路径（含盘符）应路由到循环文件源");
        assert!(open_source("C:\\videos\\missing-later.mp4", &cfg).is_ok(), "暂不存在的盘符 mp4 也应构造成功交给 open 报错");
        assert!(open_source("ffmpeg:some.mp4", &cfg).is_ok(), "ffmpeg: 前缀保持原有限源分支");
        assert!(open_source("", &cfg).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_stream_args_shape_and_even_dimensions() {
        let args = rtsp_ffmpeg_args("rtsp://user:pw@127.0.0.1:554/s", 321, 241, 7, Duration::from_millis(2500));
        let pos = |a: &str| args.iter().position(|x| x == a).unwrap_or_else(|| panic!("缺少参数 {a}: {args:?}"));
        assert!(pos("-rtsp_transport") < pos("-i"));
        assert_eq!(args[pos("-rtsp_transport") + 1], "tcp");
        assert!(pos("-rw_timeout") < pos("-i"));
        assert_eq!(args[pos("-rw_timeout") + 1], "2500000");
        assert_eq!(args[pos("-i") + 1], "rtsp://user:pw@127.0.0.1:554/s");
        assert_eq!(args[pos("-vf") + 1], "scale=320:240");
        assert_eq!(args[pos("-r") + 1], "7");
        assert!(args.windows(2).any(|w| w == ["-f", "rawvideo"]));
        assert!(args.windows(2).any(|w| w == ["-pix_fmt", "rgb24"]));
        for flag in ["-an", "-sn", "-dn"] {
            assert!(args.iter().any(|a| a == flag), "缺少 {flag}");
        }
        assert_eq!(args.last().map(|s| s.as_str()), Some("pipe:1"));
        assert!(!args.iter().any(|a| a.contains("ffprobe")));
        let tiny = rtsp_ffmpeg_args("rtsp://h/s", 64, 48, 5, Duration::from_millis(10));
        let i = tiny.iter().position(|a| a == "-rw_timeout").unwrap();
        assert!(tiny[i + 1].parse::<u64>().unwrap() >= 1_000_000);

        let lp = loop_file_ffmpeg_args(Path::new("D:/tmp/a.mp4"), 321, 241, 7);
        let lpos = |a: &str| lp.iter().position(|x| x == a).unwrap();
        assert!(lpos("-stream_loop") < lpos("-i"), "-stream_loop 必须在 -i 之前");
        assert_eq!(lp[lpos("-stream_loop") + 1], "-1");
        assert_eq!(lp[lpos("-vf") + 1], "scale=320:240");
        assert_eq!(lp.last().map(|s| s.as_str()), Some("pipe:1"));

        let s = FfmpegStreamSource::rtsp("ffmpeg", "rtsp://127.0.0.1:8554/x", 321, 15, 0, Duration::from_millis(1000));
        assert_eq!((s.width, s.height, s.fps), (320, 16, 1));
        let lf = FfmpegStreamSource::loop_file("ffmpeg", PathBuf::from("x.mp4"), 65, 49, 5, Duration::from_secs(1));
        assert_eq!((lf.width, lf.height, lf.fps), (64, 48, 5));
    }

    #[test]
    fn loop_file_source_decodes_more_than_one_cycle() {
        let dir = std::env::temp_dir().join(format!("rw-t3-loop-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("sample.mp4");
        let make = |enc: &str| {
            Command::new("ffmpeg")
                .args(["-y", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=64x48:rate=5", "-t", "0.4", "-c:v", enc, "-pix_fmt", "yuv420p"])
                .arg(&video)
                .output()
                .expect("应能启动 PATH 中的 ffmpeg 生成测试视频")
        };
        let mut out = make("libx264");
        if !out.status.success() {
            out = make("mpeg4");
        }
        assert!(out.status.success(), "ffmpeg 生成测试视频失败: {}", String::from_utf8_lossy(&out.stderr));
        assert!(std::fs::metadata(&video).unwrap().len() > 0);

        let mut cfg = MediaConfig::default();
        cfg.camera.width = 64;
        cfg.camera.height = 48;
        cfg.camera.fps = 5;
        cfg.camera.open_timeout_ms = 10000;
        cfg.camera.read_timeout_ms = 5000;
        let mut src = open_source(&video.to_string_lossy(), &cfg).expect("本地视频裸路径应构造成功");
        src.open().expect("本地循环视频应打开成功");
        for i in 0..6 {
            let f = src.next_frame(Duration::from_secs(5)).expect("读帧不应报错").unwrap_or_else(|| panic!("循环源应在第 {i} 帧前返回 Some 而非 EOF"));
            assert_eq!((f.width, f.height, f.rgb.len()), (64, 48, 64 * 48 * 3));
        }
        src.close();
        assert!(src.next_frame(Duration::from_millis(100)).is_err(), "close 后取帧应报未打开");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_local_video_spec_allows_bare_video_names_and_excludes_schemes() {
        assert!(is_local_video_spec("loop.mp4"), "纯扩展名裸文件名应判为本地循环视频");
        assert!(is_local_video_spec("LOOP.MKV"));
        assert!(is_local_video_spec("a.webm"));
        assert!(!is_local_video_spec("rtsp://127.0.0.1:8554/loop.mp4"));
        assert!(!is_local_video_spec("http://example.com/a.mp4"));
        assert!(!is_local_video_spec("images:loop.mp4"));
        assert!(!is_local_video_spec("ffmpeg:loop.mp4"));
        assert!(!is_local_video_spec("device:loop.mp4"));
        assert!(!is_local_video_spec("foo:bar.mp4"), "非盘符 scheme 前缀不当本地裸路径");
        assert!(open_source("loop.mp4", &MediaConfig::default()).is_ok(), "裸文件名 open_source 应构造 Ok");
    }

    #[test]
    fn open_source_missing_local_video_constructs_and_open_errors() {
        let mut cfg = MediaConfig::default();
        cfg.camera.open_timeout_ms = 3000;
        let spec = std::env::temp_dir().join(format!("rw-t3-missing-{}", std::process::id())).join("sub/missing.mp4");
        let mut src = open_source(&spec.to_string_lossy(), &cfg).expect("不存在的循环文件路径也应构造成功");
        let err = src.open().expect_err("不存在的视频 open 应失败并带原因");
        assert!(err.contains("ms") && err.contains("stderr 尾部"), "{err}");
        src.close();
    }

    #[test]
    fn redact_source_text_masks_userinfo_password() {
        assert_eq!(
            redact_source_text("rtsp://admin:secret123@192.168.1.64:554/a?x=1"),
            "rtsp://admin:***@192.168.1.64:554/a?x=1"
        );
        let line = redact_source_text("Error opening rtsp://u:topsecret@10.0.0.1:554/Streaming failed");
        assert!(!line.contains("topsecret"), "{line}");
        assert!(line.contains("rtsp://u:***@10.0.0.1:554/Streaming"), "{line}");
    }
}
