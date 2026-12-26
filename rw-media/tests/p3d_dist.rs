// P3d 集成测试：同目录 ffmpeg 自动查找 + ORT dll 同目录发现
use std::fs;
use std::path::{Path, PathBuf};

use rw_media::detector::discover_dylib_path;
use rw_media::record::resolve_ffmpeg;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rw-media-p3d-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn resolve_ffmpeg_uses_sibling_exe_only_for_bare_command() {
    let dir = temp_dir("ff");
    // 无同目录 exe：保持配置值
    assert_eq!(resolve_ffmpeg("ffmpeg", &dir), "ffmpeg");

    let exe = dir.join("ffmpeg.exe");
    fs::write(&exe, b"fake").unwrap();

    // 裸命令名 + 同目录有 ffmpeg.exe → 绝对路径
    let resolved = resolve_ffmpeg("ffmpeg", &dir);
    assert_eq!(Path::new(&resolved), exe.as_path());
    assert_eq!(resolve_ffmpeg("  ffmpeg  ", &dir), resolved);
    assert_eq!(resolve_ffmpeg("ffmpeg.exe", &dir), resolved);

    // 显式路径（含 / 或 \）不被覆盖
    assert_eq!(resolve_ffmpeg("C:/tools/ffmpeg.exe", &dir), "C:/tools/ffmpeg.exe");
    assert_eq!(resolve_ffmpeg("bin/ffmpeg", &dir), "bin/ffmpeg");
    assert_eq!(resolve_ffmpeg("bin\\ffmpeg", &dir), "bin\\ffmpeg");
    // 其它裸命令名找不到同名 exe 时保持原值
    assert_eq!(resolve_ffmpeg("ffprobe", &dir), "ffprobe");
    // 空值保持原值
    assert_eq!(resolve_ffmpeg("", &dir), "");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn discover_ort_dylib_only_when_env_unset_and_sibling_exists() {
    let dir = temp_dir("ort");
    assert_eq!(discover_dylib_path(None, &dir), None);
    assert_eq!(discover_dylib_path(Some("D:/env/onnxruntime.dll"), &dir), None);

    let dll = dir.join("onnxruntime.dll");
    fs::write(&dll, b"x").unwrap();
    assert_eq!(discover_dylib_path(None, &dir), Some(dll.clone()));
    assert_eq!(discover_dylib_path(Some("   "), &dir), Some(dll.clone()));
    // 已显式设环境变量时不覆盖
    assert_eq!(discover_dylib_path(Some("D:/env/onnxruntime.dll"), &dir), None);

    let _ = fs::remove_dir_all(&dir);
}
