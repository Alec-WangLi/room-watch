// P3d 集成测试：rw-vision 的 ORT dll 同目录发现
use std::fs;
use std::path::PathBuf;

use rw_vision::discover_dylib_path;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rw-vision-p3d-{tag}-{}-{}",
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
fn discover_ort_dylib_only_when_env_unset_and_sibling_exists() {
    let dir = temp_dir("ort");
    assert_eq!(discover_dylib_path(None, &dir), None);
    let dll = dir.join("onnxruntime.dll");
    fs::write(&dll, b"x").unwrap();
    assert_eq!(discover_dylib_path(None, &dir), Some(dll.clone()));
    assert_eq!(discover_dylib_path(Some(""), &dir), Some(dll.clone()));
    assert_eq!(discover_dylib_path(Some("D:/env/onnxruntime.dll"), &dir), None);
    let _ = fs::remove_dir_all(&dir);
}
