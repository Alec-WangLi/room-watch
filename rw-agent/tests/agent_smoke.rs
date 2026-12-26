//! 离线集成冒烟：用测试钩子（RW_AGENT_TEST_FAKE / FRAME_DELAY_MS / CRASH）驱动真实二进制，
//! 验证状态文件、优雅停止与 guardian 重启/暂停。
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn tmp_root(tag: &str) -> PathBuf {
    let base = std::env::var("RW_TEST_TMP").unwrap_or_else(|_| "D:/Rust/tmp/p2c_check".to_string());
    let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let d = PathBuf::from(base).join(format!("it_{}_{}_{}", tag, std::process::id(), n));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_rw-agent-cli")
}

fn write_config(root: &Path) {
    let cfg = "snapshot:\n  dir: data/captures\n  jpeg_quality: 80\n\
               record:\n  enabled: false\n\
               guardian:\n  restart_delay_seconds: 0.15\n  max_backoff_seconds: 0.3\n\
               notify:\n  channel: none\n\
               health:\n  stale_after_seconds: 120\n";
    fs::write(root.join("config.yaml"), cfg).unwrap();
}

fn make_frames(dir: &Path, n: usize) {
    fs::create_dir_all(dir).unwrap();
    for i in 0..n {
        let mut img = image::RgbImage::new(16, 16);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([(x * 8 + i as u32) as u8, y as u8, 64]);
        }
        img.save(dir.join(format!("{i:03}.png"))).unwrap();
    }
}

fn read_json(p: &Path) -> Option<serde_json::Value> {
    let s = fs::read_to_string(p).ok()?;
    serde_json::from_str(&s).ok()
}

fn rs(p: &Path) -> String {
    p.to_string_lossy().to_string()
}

#[test]
fn watch_fake_source_exits_gracefully_and_writes_status() {
    let root = tmp_root("watch");
    write_config(&root);
    let frames = root.join("frames");
    make_frames(&frames, 5);
    let out = Command::new(exe())
        .args([
            "watch",
            "--foreground",
            "--dry-run",
            "--source",
            &format!("images:{}", rs(&frames)),
            "--max-frames",
            "3",
            "--root",
            &rs(&root),
        ])
        .env("RW_AGENT_TEST_FAKE", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "exit={:?} stdout={} stderr={}", out.status.code(), stdout, stderr);
    assert!(stdout.contains("reason=graceful"), "{stdout}");

    let status = read_json(&root.join("var/state/status.json")).expect("status.json 应存在");
    assert_eq!(status["state"], "stopped", "{status}");
    assert_eq!(status["frames"], 3, "{status}");
    assert_eq!(status["dry_run"], true);
    assert_eq!(status["events_today"], 0);
    assert!(status["pid"].as_u64().unwrap() > 0);
    assert_eq!(status["source"].as_str().unwrap(), format!("images:{}", rs(&frames)));

    let last = read_json(&root.join("var/state/last_exit.json")).expect("last_exit.json 应存在");
    assert_eq!(last["reason"], "graceful");
    assert_eq!(last["code"], 0);
    assert_eq!(last["frames"], 3);
    assert_eq!(last["detail"], "max_frames");

    assert!(root.join("var/logs/agent.log").is_file(), "应写 agent.log");
    assert!(root.join("var/db/outbox.db").is_file(), "dry-run 也应建事件库");
}

#[test]
fn status_reports_online_while_running_and_stop_flow_is_graceful() {
    let root = tmp_root("stop");
    write_config(&root);
    let frames = root.join("frames");
    make_frames(&frames, 400);
    let mut child = Command::new(exe())
        .args([
            "watch",
            "--foreground",
            "--dry-run",
            "--source",
            &format!("images:{}", rs(&frames)),
            "--root",
            &rs(&root),
        ])
        .env("RW_AGENT_TEST_FAKE", "1")
        .env("RW_AGENT_TEST_FRAME_DELAY_MS", "60")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    // 等待心跳/status 落盘且至少处理 1 帧
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(v) = read_json(&root.join("var/state/status.json")) {
            if v["frames"].as_u64().unwrap_or(0) >= 1 {
                break;
            }
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("watch 未在 10s 内写出有效 status.json");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // 运行中 status --json：在线
    let out = Command::new(exe()).args(["status", "--json", "--root", &rs(&root)]).output().unwrap();
    assert!(out.status.success());
    let rep: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["online"], true, "{rep}");
    assert_eq!(rep["state"], "running", "{rep}");
    assert_eq!(rep["pid_alive"], true, "{rep}");
    assert_eq!(rep["heartbeat_fresh"], true, "{rep}");
    assert!(rep["heartbeat_age_seconds"].as_f64().unwrap() < 5.0, "{rep}");

    // stop：写 stop.request + paused，等待优雅退出
    let st = Command::new(exe()).args(["stop", "--root", &rs(&root)]).output().unwrap();
    let st_out = String::from_utf8_lossy(&st.stdout);
    let st_err = String::from_utf8_lossy(&st.stderr);
    assert!(st.status.success(), "stop 失败 stdout={st_out} stderr={st_err}");
    assert!(st_out.contains("reason=graceful"), "{st_out}");

    let wait_deadline = Instant::now() + Duration::from_secs(10);
    let exit_status = loop {
        match child.try_wait().unwrap() {
            Some(s) => break s,
            None => {
                if Instant::now() > wait_deadline {
                    let _ = child.kill();
                    panic!("watch 未在 stop 后退出");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    assert_eq!(exit_status.code(), Some(0), "优雅退出应为 exit 0");

    let last = read_json(&root.join("var/state/last_exit.json")).unwrap();
    assert_eq!(last["reason"], "graceful");
    assert_eq!(last["code"], 0);
    assert_eq!(last["detail"], "stop_request");
    assert!(root.join("var/state/paused").exists(), "stop 应写 paused 标记");
    assert!(!root.join("var/state/stop.request").exists(), "watcher 应消费 stop.request");

    // 停止后 status --json：离线
    let out2 = Command::new(exe()).args(["status", "--json", "--root", &rs(&root)]).output().unwrap();
    assert!(out2.status.success());
    let rep2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(rep2["online"], false, "{rep2}");
    assert_eq!(rep2["pid_alive"], false, "{rep2}");
    assert_eq!(rep2["paused"], true, "{rep2}");
    assert_eq!(rep2["state"], "stopped", "{rep2}");
}

#[test]
fn guardian_restarts_crashed_child_and_stops_when_paused() {
    let root = tmp_root("guard");
    write_config(&root);
    let frames = root.join("frames");
    make_frames(&frames, 2);
    let hist_path = root.join("var/state/guardian_history.jsonl");
    let mut g = Command::new(exe())
        .args([
            "guard",
            "--root",
            &rs(&root),
            "--dry-run",
            "--source",
            &format!("images:{}", rs(&frames)),
        ])
        .env("RW_AGENT_TEST_FAKE", "1")
        .env("RW_AGENT_TEST_CRASH", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    // 子进程立即异常退出 → guardian 重启计数 +1
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_restart = false;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(&hist_path) {
            if text.lines().any(|l| l.contains("\"event\":\"restart\"")) {
                saw_restart = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !saw_restart {
        let _ = g.kill();
        let _ = g.wait();
        panic!("guardian 未在 10s 内重启子进程; history={:?}", fs::read_to_string(&hist_path));
    }

    // 写 paused → guardian 不再拉起并退出
    fs::write(root.join("var/state/paused"), "{\"at_ms\":1,\"at\":\"test\"}").unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut exited = false;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = g.try_wait() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !exited {
        let _ = g.kill();
        let _ = g.wait();
        panic!("paused 后 guardian 未退出; history={:?}", fs::read_to_string(&hist_path));
    }
    let code = g.wait().unwrap().code();
    assert_eq!(code, Some(0), "guardian 正常退出应为 0");

    let text = fs::read_to_string(&hist_path).unwrap();
    let events: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let restarts: Vec<&serde_json::Value> = events.iter().filter(|e| e["event"] == "restart").collect();
    assert!(!restarts.is_empty(), "{text}");
    assert_eq!(restarts[0]["restart_count"], 1, "{text}");
    assert!(events.iter().any(|e| e["event"] == "spawn"), "{text}");
    assert!(events.iter().any(|e| e["event"] == "child_exit" && e["reason"] == "camera_error"), "{text}");
    assert!(events.iter().any(|e| e["event"] == "stop" && e["why"] == "paused"), "{text}");
    let spawn_count = events.iter().filter(|e| e["event"] == "spawn").count();
    // paused 后不再拉起
    std::thread::sleep(Duration::from_millis(400));
    let spawn_after = fs::read_to_string(&hist_path).unwrap().lines().filter(|l| l.contains("\"event\":\"spawn\"")).count();
    assert_eq!(spawn_after, spawn_count, "paused 后不应再 spawn");
}

#[test]
fn guard_once_runs_child_once_without_restart() {
    let root = tmp_root("once");
    write_config(&root);
    let frames = root.join("frames");
    make_frames(&frames, 2);
    let out = Command::new(exe())
        .args([
            "guard",
            "--once",
            "--root",
            &rs(&root),
            "--dry-run",
            "--source",
            &format!("images:{}", rs(&frames)),
            "--max-frames",
            "1",
        ])
        .env("RW_AGENT_TEST_FAKE", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "exit={:?} stdout={stdout} stderr={stderr}", out.status.code());
    assert!(stdout.contains("reason=once"), "{stdout}");
    let hist = fs::read_to_string(root.join("var/state/guardian_history.jsonl")).unwrap();
    assert!(hist.contains("\"event\":\"spawn\""), "{hist}");
    assert!(hist.contains("\"event\":\"once_exit\""), "{hist}");
    assert!(!hist.contains("\"event\":\"restart\""), "once 不重启: {hist}");
    let last = read_json(&root.join("var/state/last_exit.json")).unwrap();
    assert_eq!(last["reason"], "graceful");
    assert_eq!(last["frames"], 1);
}
