use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::thread;
use std::time::Duration;

/// 真实二进制 `rw-aux-cli heartbeat --test --url http://127.0.0.1:<port>/ping` 打到本地 mock。
#[test]
fn cli_heartbeat_test_hits_local_mock() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut buf = [0u8; 2048];
        let n = stream.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        let _ = stream.flush();
        req
    });
    let url = format!("http://{addr}/ping");
    let out = Command::new(env!("CARGO_BIN_EXE_rw-aux-cli"))
        .args(["heartbeat", "--test", "--url", &url, "--timeout", "3", "--json"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout} stderr={stderr}");
    assert!(stdout.contains("\"ok\":true"), "{stdout}");
    let req = handle.join().unwrap();
    assert!(req.starts_with("GET /ping HTTP/1.1"), "{req}");
}

/// `autostart --status` 只读，测试键上执行不写注册表。
#[test]
fn cli_autostart_status_is_readonly() {
    let out = Command::new(env!("CARGO_BIN_EXE_rw-aux-cli"))
        .args([
            "autostart",
            "--status",
            "--key",
            r"HKCU\Software\room-watch-autostart-test",
            "--value-name",
            "room-watch-test",
            "--json",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout={stdout}");
    assert!(stdout.contains("\"ok\":true"), "{stdout}");
    assert!(stdout.contains("\"enabled\":false"), "{stdout}");
    // F7-B1：status 兼容旧字段，新增看门狗任务字段
    assert!(stdout.contains("\"watchdog_enabled\":"), "{stdout}");
    assert!(stdout.contains("\"watchdog_task\":\"room-watch-watchdog\""), "{stdout}");
}

/// `say` 在 voice.enabled=false 时清晰失败（不启动音频链）。
#[test]
fn cli_say_reports_disabled_clearly() {
    let dir = std::env::temp_dir().join(format!("rw-aux-say-disabled-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), "voice:\n  enabled: false\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rw-aux-cli"))
        .args(["say", "--text", "你好", "--root", dir.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "stdout={stdout} stderr={stderr}");
    assert!(stdout.contains("\"ok\":false"), "{stdout}");
    assert!(stderr.contains("voice.enabled: false") || stdout.contains("voice.enabled: false"), "stdout={stdout} stderr={stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}
