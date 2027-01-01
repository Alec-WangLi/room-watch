//! 录像：预录环形缓冲 + ffmpeg 子进程 H.264 编码（rawvideo 管道）+ 优雅收尾（写完 moov）。
//!
//! 预录：平时把最近 `pre_roll_seconds * fps` 帧以 JPEG 字节存入环形缓冲
//! （回执里约定存压缩帧，避免 720p 原始帧 2.7MB/帧 撑爆内存）；超出
//! `pre_roll_max_bytes` 按最旧淘汰。触发时先倒进编码器再续写实时帧。
//! 编码器自动回退：h264_mf → h264_nvenc → libx264（启动前用 lavfi 小样实测可用性）。
//! 收尾：关闭 stdin 让 ffmpeg 自然结束并写 moov；`stop()` 有 `join_timeout_seconds`
//! 超时兜底，超时则强杀并返回错误（文件可能不完整）。

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::RgbImage;

use crate::capture::Frame;
use crate::snapshot::encode_jpeg_to_vec;

#[derive(Debug, Clone)]
pub struct RecordConfig {
    pub enabled: bool,
    pub pre_roll_seconds: f64,
    pub pre_roll_jpeg_quality: u8,
    pub pre_roll_max_bytes: usize,
    pub max_seconds: f64,
    pub fps: f64,
    pub encoder: String,
    pub ffmpeg: String,
    pub stop_timeout_seconds: f64,
    pub queue_size: usize,
}

impl Default for RecordConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            pre_roll_seconds: 8.0,
            pre_roll_jpeg_quality: 80,
            pre_roll_max_bytes: 128 * 1024 * 1024,
            max_seconds: 300.0,
            fps: 10.0,
            encoder: "auto".into(),
            ffmpeg: "ffmpeg".into(),
            stop_timeout_seconds: 8.0,
            queue_size: 120,
        }
    }
}

/// 环形预录缓冲：存最近 N 帧的 JPEG 字节（满则顶掉最旧）。
pub struct PreRollBuffer {
    capacity: usize,
    quality: u8,
    max_bytes: usize,
    items: VecDeque<Vec<u8>>,
    bytes: usize,
}

impl PreRollBuffer {
    pub fn new(seconds: f64, fps: f64, quality: u8, max_bytes: usize) -> Self {
        let capacity = if seconds.is_finite() && seconds > 0.0 && fps.is_finite() && fps > 0.0 {
            (seconds * fps).round() as usize
        } else {
            0
        };
        Self {
            capacity,
            quality: quality.clamp(1, 100),
            max_bytes: max_bytes.max(1),
            items: VecDeque::new(),
            bytes: 0,
        }
    }

    pub fn enabled(&self) -> bool {
        self.capacity > 0
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn bytes_held(&self) -> usize {
        self.bytes
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.bytes = 0;
    }

    pub fn push(&mut self, frame: &Frame) {
        if !self.enabled() || frame.width == 0 || frame.height == 0 {
            return;
        }
        let Ok(jpg) = encode_jpeg_to_vec(frame, self.quality) else {
            return;
        };
        if jpg.len() > self.max_bytes {
            return;
        }
        while self.items.len() >= self.capacity || self.bytes + jpg.len() > self.max_bytes {
            match self.items.pop_front() {
                Some(old) => self.bytes -= old.len(),
                None => break,
            }
        }
        self.bytes += jpg.len();
        self.items.push_back(jpg);
    }

    /// 取出全部缓冲并清空，按时间从旧到新。
    pub fn drain(&mut self) -> Vec<Vec<u8>> {
        let out: Vec<Vec<u8>> = self.items.drain(..).collect();
        self.bytes = 0;
        out
    }
}

/// 解析 ffmpeg 可执行文件：配置为裸命令名（不含 `/` 或 `\`，如 `ffmpeg` / `ffmpeg.exe`）
/// 且 exe 同目录存在同名 `.exe` 时返回该绝对路径；否则保持配置值。
pub fn resolve_ffmpeg(configured: &str, exe_dir: &Path) -> String {
    let t = configured.trim();
    if t.is_empty() || t.contains('/') || t.contains('\\') {
        return configured.to_string();
    }
    let file = if t.to_ascii_lowercase().ends_with(".exe") {
        t.to_string()
    } else {
        format!("{t}.exe")
    };
    let cand = exe_dir.join(&file);
    if cand.is_file() {
        cand.to_string_lossy().into_owned()
    } else {
        configured.to_string()
    }
}

/// 以当前进程 exe 所在目录解析 ffmpeg（打包分发后同目录 `ffmpeg.exe` 自动生效）。
pub fn resolve_record_ffmpeg(configured: &str) -> String {
    match std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    {
        Some(dir) => resolve_ffmpeg(configured, &dir),
        None => configured.to_string(),
    }
}

/// 录像就绪标记：`<video>.recording` 存在表示 ffmpeg 仍在写（或收尾失败，文件不可播）；
/// 成功收尾后删除 `.recording` 并写入 `<video>.ready`。界面/通知只在无 `.recording` 时展示视频。
pub fn recording_marker_for(video: &Path) -> PathBuf {
    let mut s = video.as_os_str().to_os_string();
    s.push(".recording");
    PathBuf::from(s)
}

pub fn ready_marker_for(video: &Path) -> PathBuf {
    let mut s = video.as_os_str().to_os_string();
    s.push(".ready");
    PathBuf::from(s)
}

/// 以不截断方式刷新 `.recording` mtime；文件缺失/为空时写入一小段非敏感文本后刷新时间。
pub fn touch_recording_marker_file(marker: &Path) -> Result<(), String> {
    let mut f = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(marker)
        .map_err(|e| format!("打开录像标记失败 {}: {e}", marker.display()))?;
    let empty = f.metadata().map(|m| m.len() == 0).unwrap_or(true);
    if empty {
        f.write_all(format!("recording pid={}\n", std::process::id()).as_bytes())
            .map_err(|e| format!("写入录像标记失败 {}: {e}", marker.display()))?;
    }
    f.set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::now()))
        .map_err(|e| format!("刷新录像标记时间失败 {}: {e}", marker.display()))?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct RecordOutcome {
    pub path: PathBuf,
    pub encoder: String,
    pub written: u64,
    pub dropped: u64,
    pub bytes: u64,
}

struct Active {
    tx: Option<SyncSender<(usize, usize, Vec<u8>)>>,
    child: Child,
    writer: Option<JoinHandle<Result<u64, String>>>,
    stderr: Arc<Mutex<String>>,
    stderr_reader: Option<JoinHandle<()>>,
    path: PathBuf,
    encoder: String,
}

pub struct Recorder {
    cfg: RecordConfig,
    pre_roll: PreRollBuffer,
    size: Option<(usize, usize)>,
    active: Option<Active>,
    selected_encoder: Option<String>,
    pub written: u64,
    pub dropped: u64,
    pub frames_seen: u64,
    last_error: Option<String>,
    last_touch: Instant,
}

impl Recorder {
    pub fn new(cfg: RecordConfig) -> Self {
        let fps = if cfg.fps > 0.0 { cfg.fps } else { 10.0 };
        let pre_roll = PreRollBuffer::new(
            cfg.pre_roll_seconds,
            fps,
            cfg.pre_roll_jpeg_quality,
            cfg.pre_roll_max_bytes,
        );
        Self {
            cfg,
            pre_roll,
            size: None,
            active: None,
            selected_encoder: None,
            written: 0,
            dropped: 0,
            frames_seen: 0,
            last_error: None,
            last_touch: Instant::now(),
        }
    }

    pub fn recording(&self) -> bool {
        self.active.is_some()
    }

    pub fn selected_encoder(&self) -> Option<&str> {
        self.selected_encoder.as_deref()
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn pre_roll_len(&self) -> usize {
        self.pre_roll.len()
    }

    pub fn pre_roll_bytes(&self) -> usize {
        self.pre_roll.bytes_held()
    }

    /// 每帧调用：录像中投喂写队列（队列满丢帧不阻塞），否则攒进预录缓冲。
    pub fn observe(&mut self, frame: &Frame, _now_ms: u64) {
        if !self.cfg.enabled {
            return;
        }
        if frame.width == 0 || frame.height == 0 || frame.rgb.len() != frame.width * frame.height * 3 {
            return;
        }
        self.frames_seen += 1;
        if self.size.is_none() {
            self.size = Some((frame.width, frame.height));
        }
        if self.active.is_some() {
            // 每 ≥5 秒自动刷新一次 .recording mtime；失败只记 last_error，绝不中断正常录像写帧
            if self.last_touch.elapsed() >= Duration::from_secs(5) {
                if let Err(e) = self.touch_recording_marker() {
                    self.last_error = Some(e);
                }
            }
            let mut failed = false;
            if let Some(active) = self.active.as_ref() {
                if let Some(tx) = active.tx.as_ref() {
                    if tx
                        .try_send((frame.width, frame.height, frame.rgb.clone()))
                        .is_err()
                    {
                        failed = true;
                    }
                } else {
                    failed = true;
                }
            }
            if failed {
                self.dropped += 1;
            }
        } else {
            self.pre_roll.push(frame);
        }
    }

    /// 开始录像：选编码器、起 ffmpeg、把预录缓冲倒进视频开头。返回写入路径。
    pub fn start(&mut self, path: &Path, _now_ms: u64) -> Result<PathBuf, String> {
        if !self.cfg.enabled {
            return Err("录像已禁用（record.enabled=false）".into());
        }
        if self.active.is_some() {
            return Err("已有录像进行中".into());
        }
        let (w, h) = self
            .size
            .ok_or_else(|| "尚未收到任何画面，无法开始录像".to_string())?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建录像目录失败 {}: {e}", parent.display()))?;
        }
        let encoder = match self.selected_encoder.clone() {
            Some(e) => e,
            None => {
                let e = select_encoder(&self.cfg.ffmpeg, &self.cfg.encoder)?;
                self.selected_encoder = Some(e.clone());
                e
            }
        };
        let pre = self.pre_roll.drain();
        let rec_marker = recording_marker_for(path);
        let _ = fs::remove_file(ready_marker_for(path));
        fs::write(&rec_marker, format!("started_ms={_now_ms}\n"))
            .map_err(|e| format!("写入录像开始标记失败 {}: {e}", rec_marker.display()))?;
        self.last_touch = Instant::now();
        let active = match spawn_active(&self.cfg, &encoder, path, w, h, pre) {
            Ok(a) => a,
            Err(e) => {
                let _ = fs::remove_file(&rec_marker);
                return Err(e);
            }
        };
        self.active = Some(active);
        self.last_touch = Instant::now();
        Ok(path.to_path_buf())
    }

    /// 录像进行中刷新 `.recording` 心跳（供外层循环/断流无帧期间周期调用）；无活跃录像返回 `Ok(false)`。
    pub fn touch_recording_marker(&mut self) -> Result<bool, String> {
        let Some(active) = self.active.as_ref() else {
            return Ok(false);
        };
        let marker = recording_marker_for(&active.path);
        touch_recording_marker_file(&marker)?;
        self.last_touch = Instant::now();
        Ok(true)
    }

    /// 收尾：关闭输入 → 等 ffmpeg 写完 moov → 超时强杀并报错。
    pub fn stop(&mut self, _reason: &str) -> Result<RecordOutcome, String> {
        let Some(mut active) = self.active.take() else {
            return Err("当前没有进行中的录像".into());
        };
        drop(active.tx.take());
        let timeout = Duration::from_secs_f64(self.cfg.stop_timeout_seconds.max(0.5));
        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let mut status: Option<std::process::ExitStatus> = None;
        loop {
            match active.child.try_wait() {
                Ok(Some(st)) => {
                    status = Some(st);
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = active.child.kill();
                        let _ = active.child.wait();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    self.last_error = Some(format!("等待 ffmpeg 退出失败: {e}"));
                    let _ = active.child.kill();
                    let _ = active.child.wait();
                    break;
                }
            }
        }
        let wres = match active.writer.take() {
            Some(h) => h.join().unwrap_or_else(|_| Err("录像写线程异常退出".into())),
            None => Err("录像写线程缺失".into()),
        };
        if let Some(h) = active.stderr_reader.take() {
            let _ = h.join();
        }
        let stderr = active
            .stderr
            .lock()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let stderr_tail = tail_chars(&stderr, 400);

        let result: Result<(), String> = if timed_out {
            Err(format!(
                "ffmpeg 未在 {:.1}s 内完成收尾，已强制结束（文件可能不完整）",
                self.cfg.stop_timeout_seconds
            ))
        } else if let Err(e) = &wres {
            Err(format!("{e}（stderr: {stderr_tail}）"))
        } else {
            match status {
                Some(st) if st.success() => Ok(()),
                Some(st) => Err(format!("ffmpeg 退出码非零: {st}（stderr: {stderr_tail}）")),
                None => Err(format!("ffmpeg 状态未知（stderr: {stderr_tail}）")),
            }
        };

        match result {
            Ok(()) => {
                let written = wres.unwrap_or(0);
                self.written += written;
                let bytes = fs::metadata(&active.path).map(|m| m.len()).unwrap_or(0);
                // 只有 ffmpeg 正常退出（moov 已写完）才移除 .recording 并标记 ready；
                // 失败路径保留 .recording，让界面/通知继续把未完成文件当作不可播。
                let _ = fs::remove_file(recording_marker_for(&active.path));
                let _ = fs::write(
                    ready_marker_for(&active.path),
                    format!("bytes={bytes}\nwritten={written}\nencoder={}\n", active.encoder),
                );
                Ok(RecordOutcome {
                    path: active.path,
                    encoder: active.encoder,
                    written,
                    dropped: self.dropped,
                    bytes,
                })
            }
            Err(e) => {
                let msg = format!("录像收尾失败（{}）: {e}", active.path.display());
                self.last_error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// 进程退出前调用：确保最后一段录像被正确收尾。
    pub fn shutdown(&mut self) {
        if self.active.is_some() {
            let _ = self.stop("shutdown");
        }
        self.pre_roll.clear();
    }
}

/// 依次探测候选 H.264 编码器：`auto` 走 h264_mf → h264_nvenc → libx264；
/// 显式配置的编码器优先试，再按内置顺序兜底。
pub fn select_encoder(ffmpeg: &str, preferred: &str) -> Result<String, String> {
    let chain = ["h264_mf", "h264_nvenc", "libx264"];
    let pref = preferred.trim();
    let mut candidates: Vec<String> = Vec::new();
    if !pref.is_empty() && pref != "auto" {
        candidates.push(pref.to_string());
    }
    for c in chain {
        if !candidates.iter().any(|x| x == c) {
            candidates.push(c.to_string());
        }
    }
    let mut failures: Vec<String> = Vec::new();
    for enc in &candidates {
        let out = Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=160x120:d=0.2:r=10",
                "-frames:v",
                "1",
                "-an",
                "-c:v",
            ])
            .arg(enc)
            .args(["-pix_fmt", "yuv420p", "-f", "null", "-"])
            .output()
            .map_err(|e| format!("无法运行 ffmpeg（{ffmpeg}）探测编码器: {e}"))?;
        if out.status.success() {
            return Ok(enc.clone());
        }
        let err = String::from_utf8_lossy(&out.stderr);
        failures.push(format!("{enc}: {}", tail_chars(err.trim(), 100)));
    }
    Err(format!(
        "没有可用的 H.264 编码器（试过 {}）: {}",
        candidates.join(" -> "),
        failures.join(" | ")
    ))
}

fn spawn_active(
    cfg: &RecordConfig,
    encoder: &str,
    path: &Path,
    w: usize,
    h: usize,
    pre: Vec<Vec<u8>>,
) -> Result<Active, String> {
    let fps = if cfg.fps > 0.0 { cfg.fps } else { 10.0 };
    let ew = w - (w % 2);
    let eh = h - (h % 2);
    if ew < 2 || eh < 2 {
        return Err(format!("画面尺寸过小，无法编码: {w}x{h}"));
    }
    let mut cmd = Command::new(&cfg.ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-f")
        .arg("rawvideo")
        .arg("-pix_fmt")
        .arg("rgb24")
        .arg("-s")
        .arg(format!("{ew}x{eh}"))
        .arg("-r")
        .arg(format!("{fps}"))
        .arg("-i")
        .arg("pipe:0")
        .arg("-an")
        .arg("-c:v")
        .arg(encoder)
        .arg("-pix_fmt")
        .arg("yuv420p")
        .arg("-movflags")
        .arg("+faststart")
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 ffmpeg 失败（{}）: {e}", cfg.ffmpeg))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "ffmpeg stdin 不可用".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "ffmpeg stderr 不可用".to_string())?;

    let err_buf = Arc::new(Mutex::new(String::new()));
    let err_clone = err_buf.clone();
    let stderr_reader = std::thread::spawn(move || {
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

    let (tx, rx) = sync_channel::<(usize, usize, Vec<u8>)>(cfg.queue_size.max(1));
    let writer = std::thread::spawn(move || writer_loop(stdin, rx, pre, (ew, eh)));

    Ok(Active {
        tx: Some(tx),
        child,
        writer: Some(writer),
        stderr: err_buf,
        stderr_reader: Some(stderr_reader),
        path: path.to_path_buf(),
        encoder: encoder.to_string(),
    })
}

fn writer_loop(
    mut stdin: ChildStdin,
    rx: Receiver<(usize, usize, Vec<u8>)>,
    pre: Vec<Vec<u8>>,
    target: (usize, usize),
) -> Result<u64, String> {
    let mut written = 0u64;
    for jpg in pre {
        let Ok(img) = image::load_from_memory(&jpg) else {
            continue;
        };
        let buf = fit_frame(img.to_rgb8(), target.0, target.1);
        stdin
            .write_all(&buf)
            .map_err(|e| format!("写入 ffmpeg 失败（预录帧）: {e}"))?;
        written += 1;
    }
    while let Ok((w, h, rgb)) = rx.recv() {
        let buf = fit_raw(rgb, w, h, target.0, target.1);
        stdin
            .write_all(&buf)
            .map_err(|e| format!("写入 ffmpeg 失败: {e}"))?;
        written += 1;
    }
    drop(stdin);
    Ok(written)
}

fn fit_frame(img: RgbImage, tw: usize, th: usize) -> Vec<u8> {
    if img.width() as usize == tw && img.height() as usize == th {
        return img.into_raw();
    }
    image::imageops::resize(&img, tw as u32, th as u32, FilterType::Triangle).into_raw()
}

fn fit_raw(rgb: Vec<u8>, w: usize, h: usize, tw: usize, th: usize) -> Vec<u8> {
    if w == tw && h == th {
        return rgb;
    }
    match RgbImage::from_raw(w as u32, h as u32, rgb) {
        Some(img) => {
            image::imageops::resize(&img, tw as u32, th as u32, FilterType::Triangle).into_raw()
        }
        None => vec![0u8; tw * th * 3],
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

#[cfg(test)]
mod tests {
    use super::*;

    fn color_frame(w: usize, h: usize, rgb: [u8; 3]) -> Frame {
        let mut data = vec![0u8; w * h * 3];
        for px in data.chunks_exact_mut(3) {
            px.copy_from_slice(&rgb);
        }
        Frame { rgb: data, width: w, height: h, ts_ms: 0 }
    }

    #[test]
    fn touch_recording_marker_updates_mtime_keeps_content_and_idle_returns_false() {
        let mut rec = Recorder::new(RecordConfig::default());
        assert_eq!(rec.touch_recording_marker().unwrap(), false, "无活跃录像返回 Ok(false)");

        let dir = std::env::temp_dir().join(format!("rw_rec_touch_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("test.mp4.recording");
        let content = b"started_ms=1700000000000 keep-me";
        fs::write(&marker, content).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(120);
        fs::File::options().write(true).open(&marker).unwrap().set_modified(old).unwrap();
        let before = fs::metadata(&marker).unwrap().modified().unwrap();
        assert!(before.elapsed().unwrap() >= Duration::from_secs(100));

        touch_recording_marker_file(&marker).unwrap();
        assert_eq!(fs::read(&marker).unwrap(), content, "touch 不得截断或损坏 marker 原有内容");
        let after = fs::metadata(&marker).unwrap().modified().unwrap();
        assert!(after.elapsed().unwrap() < Duration::from_secs(5), "mtime 已刷新为当前时间: {after:?}");

        fs::remove_file(&marker).unwrap();
        touch_recording_marker_file(&marker).unwrap();
        assert!(fs::metadata(&marker).unwrap().len() > 0, "marker 丢失时重建并写入非敏感文本");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preroll_keeps_last_capacity_frames_in_order() {
        let mut buf = PreRollBuffer::new(0.3, 10.0, 85, 10 * 1024 * 1024);
        assert_eq!(buf.capacity(), 3);
        for rgb in [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 0, 0], [0, 0, 255]] {
            buf.push(&color_frame(32, 32, rgb));
        }
        let out = buf.drain();
        assert_eq!(out.len(), 3);
        assert_eq!(buf.len(), 0);
        // 推入顺序: red, green, blue, red, blue -> 保留最后 3 帧: blue, red, blue
        let b0 = image::load_from_memory(&out[0]).unwrap().to_rgb8().get_pixel(8, 8).0;
        assert!(b0[2] > b0[0] && b0[2] > b0[1], "oldest kept should be blue: {:?}", b0);
        let r1 = image::load_from_memory(&out[1]).unwrap().to_rgb8().get_pixel(8, 8).0;
        assert!(r1[0] > r1[1] && r1[0] > r1[2], "second kept should be red: {:?}", r1);
        let b2 = image::load_from_memory(&out[2]).unwrap().to_rgb8().get_pixel(8, 8).0;
        assert!(b2[2] > b2[0] && b2[2] > b2[1], "last should be blue: {:?}", b2);
    }

    #[test]
    fn preroll_disabled_when_zero_seconds() {
        let mut buf = PreRollBuffer::new(0.0, 10.0, 80, 1024);
        assert!(!buf.enabled());
        buf.push(&color_frame(16, 16, [255, 255, 255]));
        assert_eq!(buf.len(), 0);
        assert!(buf.drain().is_empty());
    }

    #[test]
    fn preroll_memory_cap_evicts_oldest() {
        let mut buf = PreRollBuffer::new(10.0, 10.0, 80, 1500);
        for _ in 0..10 {
            buf.push(&color_frame(64, 64, [120, 40, 200]));
        }
        assert!(buf.bytes_held() <= 1500, "bytes={}", buf.bytes_held());
        assert!(!buf.is_empty() && buf.len() < 10, "len={} bytes={}", buf.len(), buf.bytes_held());
    }
}
