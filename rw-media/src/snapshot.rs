//! JPEG 抓拍与命名：沿用旧版 `data/captures/<YYYY-MM-DD>/<HHMMSS>.jpg`，录像同名并列 `.mp4`。

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::capture::Frame;

#[derive(Debug, Clone)]
pub struct SnapshotConfig {
    pub dir: String,
    pub jpeg_quality: u8,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self { dir: "data/captures".into(), jpeg_quality: 90 }
    }
}

/// 注入的本地时间戳：`date` = YYYY-MM-DD，`hms` = HHMMSS。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalStamp {
    pub date: String,
    pub hms: String,
}

impl LocalStamp {
    pub fn from_parts(year: u16, month: u16, day: u16, hour: u16, minute: u16, second: u16) -> Self {
        Self {
            date: format!("{:04}-{:02}-{:02}", year, month, day),
            hms: format!("{:02}{:02}{:02}", hour, minute, second),
        }
    }

    pub fn now() -> Self {
        let (y, mo, d, h, mi, s) = local_parts();
        Self::from_parts(y, mo, d, h, mi, s)
    }
}

#[cfg(windows)]
#[repr(C)]
struct WinSystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetLocalTime(lp_system_time: *mut WinSystemTime);
}

#[cfg(windows)]
fn local_parts() -> (u16, u16, u16, u16, u16, u16) {
    let mut st = WinSystemTime {
        year: 1970, month: 1, day_of_week: 0, day: 1,
        hour: 0, minute: 0, second: 0, milliseconds: 0,
    };
    unsafe { GetLocalTime(&mut st) };
    (st.year, st.month, st.day, st.hour, st.minute, st.second)
}

#[cfg(not(windows))]
fn local_parts() -> (u16, u16, u16, u16, u16, u16) {
    // 非 Windows 仅编译/测试兜底：按 UTC 近似（本项目目标平台为 Windows）
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as u16, m as u16, d as u16, (rem / 3600) as u16, ((rem % 3600) / 60) as u16, (rem % 60) as u16)
}

/// 抓拍路径：`<captures_root>/<YYYY-MM-DD>/<HHMMSS>.jpg`
/// （传入的是抓拍根目录，通常是 `DataPaths::captures_dir()` 或 CLI 的 `--out`）。
pub fn snapshot_path(captures_root: &Path, stamp: &LocalStamp) -> PathBuf {
    captures_root.join(&stamp.date).join(format!("{}.jpg", stamp.hms))
}

/// 毫秒+序号唯一抓拍路径：`<root>/<date>/<HHMMSS_mmm_NNNN>.jpg`。
/// 同进程同毫秒靠 AtomicU64 单调序号区分；若磁盘已存在（跨进程/重启撞号）继续递增后缀直到不存在。
pub fn snapshot_path_millis(captures_root: &Path, stamp: &LocalStamp, ts_ms: i64) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = captures_root.join(&stamp.date);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut n = seq % 10000;
    loop {
        let stem = format!("{}_{:03}_{:04}", stamp.hms, ts_ms.rem_euclid(1000), n);
        let candidate = dir.join(format!("{stem}.jpg"));
        if !candidate.exists() {
            return candidate;
        }
        n = (n + 1) % 10000;
    }
}

/// 同名并列：`120530.jpg` -> `120530.mp4`。
pub fn video_path_for(snapshot: &Path) -> PathBuf {
    snapshot.with_extension("mp4")
}

pub fn encode_jpeg_to_vec(frame: &Frame, quality: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100));
        enc.encode(&frame.rgb, frame.width as u32, frame.height as u32, image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("JPEG 编码失败: {e}"))?;
    }
    Ok(out)
}

pub fn write_jpeg(path: &Path, frame: &Frame, quality: u8) -> Result<u64, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败 {}: {e}", parent.display()))?;
    }
    let file = File::create(path).map_err(|e| format!("创建图片失败 {}: {e}", path.display()))?;
    let mut writer = BufWriter::new(file);
    {
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, quality.clamp(1, 100));
        enc.encode(&frame.rgb, frame.width as u32, frame.height as u32, image::ExtendedColorType::Rgb8)
            .map_err(|e| format!("JPEG 编码失败: {e}"))?;
    }
    writer.flush().map_err(|e| format!("刷新图片失败: {e}"))?;
    fs::metadata(path).map(|m| m.len()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let base = match std::env::var("RW_TMP_DIR") {
            Ok(v) if !v.trim().is_empty() => PathBuf::from(v),
            _ => std::env::temp_dir().join("rw_media_test"),
        };
        base.join(format!("{}-{}", tag, std::process::id()))
    }

    #[test]
    fn snapshot_and_video_paths_share_date_stem() {
        let root = Path::new("D:/data/captures");
        let stamp = LocalStamp::from_parts(2026, 12, 26, 7, 45, 39);
        let jpg = snapshot_path(root, &stamp);
        assert_eq!(jpg, PathBuf::from("D:/data/captures/2026-12-26/074539.jpg"));
        let mp4 = video_path_for(&jpg);
        assert_eq!(mp4, PathBuf::from("D:/data/captures/2026-12-26/074539.mp4"));
        assert_eq!(jpg.parent(), mp4.parent());
        assert_eq!(jpg.file_stem(), mp4.file_stem());
    }

    #[test]
    fn stamp_formats_zero_padded() {
        let stamp = LocalStamp::from_parts(2026, 1, 2, 3, 4, 5);
        assert_eq!(stamp.date, "2026-01-02");
        assert_eq!(stamp.hms, "030405");
    }

    #[test]
    fn snapshot_path_millis_unique_collision_checked_and_stem_format() {
        let root = tmp_dir("millis");
        let _ = fs::remove_dir_all(&root);
        let stamp = LocalStamp::from_parts(2026, 12, 27, 12, 5, 30);
        let mut set = std::collections::HashSet::new();
        for _ in 0..50 {
            let p = snapshot_path_millis(&root, &stamp, 1_700_000_000_123);
            assert_eq!(p.parent(), Some(root.join(&stamp.date).as_path()));
            let stem = p.file_stem().unwrap().to_str().unwrap().to_string();
            let parts: Vec<&str> = stem.split('_').collect();
            assert_eq!(parts.len(), 3, "HHMMSS_mmm_NNNN 三段格式: {stem}");
            assert_eq!(parts[0], "120530");
            assert_eq!(parts[1], "123");
            assert_eq!(parts[2].len(), 4);
            assert!(parts[2].bytes().all(|b| b.is_ascii_digit()));
            assert_eq!(video_path_for(&p).file_stem(), p.file_stem());
            assert!(set.insert(p), "同一进程同一毫秒连续调用绝不重名");
        }
        // 磁盘已存在撞号文件时继续递增后缀直到不存在
        let first = snapshot_path_millis(&root, &stamp, 1_700_000_000_123);
        fs::create_dir_all(first.parent().unwrap()).unwrap();
        fs::write(&first, b"occupied").unwrap();
        for _ in 0..5 {
            let next = snapshot_path_millis(&root, &stamp, 1_700_000_000_123);
            assert_ne!(next, first, "磁盘已存在的候选名必须避开");
            assert!(!next.exists());
        }
        // 负余数毫秒也保持 000-999
        let neg = snapshot_path_millis(&root, &stamp, -1);
        assert_eq!(neg.file_stem().unwrap().to_str().unwrap().split('_').nth(1), Some("999"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn write_jpeg_creates_decodable_file() {
        let dir = tmp_dir("snap");
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("captures");
        let stamp = LocalStamp::from_parts(2026, 12, 26, 7, 45, 39);
        let path = snapshot_path(&root, &stamp);
        let mut rgb = vec![0u8; 32 * 24 * 3];
        for px in rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&[200, 10, 10]);
        }
        let frame = Frame { rgb, width: 32, height: 24, ts_ms: 0 };
        let bytes = write_jpeg(&path, &frame, 90).unwrap();
        assert_eq!(bytes, fs::metadata(&path).unwrap().len());
        assert!(bytes > 100);
        let img = image::open(&path).unwrap().to_rgb8();
        assert_eq!((img.width(), img.height()), (32, 24));
        let px = img.get_pixel(16, 12).0;
        assert!(px[0] > 150 && px[1] < 90, "pixel={:?}", px);
        let _ = fs::remove_dir_all(&dir);
    }
}
