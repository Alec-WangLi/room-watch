//! guardian 守护：spawn 同 exe 的 `watch --foreground`，子进程异常退出按指数退避重启；
//! `paused` / `stop.request` / 正常退出（graceful+0）不拉起；退出历史追加
//! `var/state/guardian_history.jsonl`。
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::watcher::{
    self, guardian_history_path, is_paused, read_last_exit, stop_requested, ExitOutcome, Logger,
};

/// `consecutive_failures` 为 1 基（第 1 次失败 → base；第 2 次 → 2*base；封顶 max）。
#[derive(Debug, Clone, PartialEq)]
pub enum GuardianAction {
    Restart { delay_seconds: f64 },
    Stop { reason: String },
}

pub fn decide_guardian_action(
    exit_reason: &str,
    exit_code: i32,
    paused: bool,
    stop_requested_flag: bool,
    consecutive_failures: u32,
    base_delay: f64,
    max_delay: f64,
) -> GuardianAction {
    if paused {
        return GuardianAction::Stop { reason: "paused".into() };
    }
    if stop_requested_flag {
        return GuardianAction::Stop { reason: "stop_requested".into() };
    }
    if exit_reason == "graceful" && exit_code == 0 {
        return GuardianAction::Stop { reason: "graceful".into() };
    }
    let base = base_delay.max(0.05);
    let max = max_delay.max(base);
    let exp = consecutive_failures.saturating_sub(1).min(20);
    let delay = (base * 2f64.powi(exp as i32)).min(max).max(base);
    GuardianAction::Restart { delay_seconds: delay }
}

/// 连续失败计数：子进程存活 ≥ healthy_seconds 视为健康，下次失败重新从 1 开始。
pub fn next_consecutive_failures(prev: u32, uptime_seconds: f64, healthy_seconds: f64) -> u32 {
    if uptime_seconds >= healthy_seconds {
        0
    } else {
        prev.saturating_add(1)
    }
}

pub fn append_history(root: &Path, event: &serde_json::Value) {
    let p = guardian_history_path(root);
    if let Some(d) = p.parent() {
        let _ = fs::create_dir_all(d);
    }
    let line = format!("{event}\n");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let _ = f.write_all(line.as_bytes());
    }
}

#[derive(Debug, Clone)]
pub struct GuardOptions {
    pub root: std::path::PathBuf,
    pub config_path: std::path::PathBuf,
    pub dry_run: bool,
    pub source: Option<String>,
    pub max_frames: Option<u64>,
    /// 只拉起一次，不重启
    pub once: bool,
}

fn sleep_interruptible(root: &Path, secs: f64) -> bool {
    let deadline = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
    loop {
        if is_paused(root) || stop_requested(root) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(100)));
    }
}

/// 外部心跳后台线程：无 URL / interval<=0 时不启动（不联网）。
struct HeartbeatRunner {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HeartbeatRunner {
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for HeartbeatRunner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn maybe_start_heartbeat(
    root: std::path::PathBuf,
    cfg: rw_aux::heartbeat::HeartbeatConfig,
    logger: Logger,
) -> Option<HeartbeatRunner> {
    if !cfg.configured() || !(cfg.interval_minutes > 0.0) {
        return None;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stop_w = stop.clone();
    let handle = thread::spawn(move || {
        let mut hb = rw_aux::heartbeat::Heartbeat::new();
        while !stop_w.load(Ordering::Relaxed) {
            let at_ms = rw_core::now_ms();
            let t0 = Instant::now();
            let outcome = hb.maybe_ping(at_ms, &cfg.url, cfg.interval_minutes, cfg.timeout_seconds);
            let elapsed_ms = t0.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            // 每次真实 ping 的结果落盘 var/state/heartbeat_last.json（跳过类不写）
            rw_aux::heartbeat::track_outcome(Some(&root), at_ms, elapsed_ms, &outcome);
            match outcome {
                rw_aux::heartbeat::PingOutcome::Sent { status } => {
                    logger.info(&format!("heartbeat ok status={status}"));
                }
                rw_aux::heartbeat::PingOutcome::Failed(e) => {
                    logger.warn(&format!("heartbeat failed: {e}"));
                }
                _ => {}
            }
            for _ in 0..2 {
                if stop_w.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    });
    Some(HeartbeatRunner { stop, handle: Some(handle) })
}

/// guardian pid 文件守卫：退出（含提前 return）时 best-effort 删除。
struct GuardianPidFile {
    root: std::path::PathBuf,
    pid: u32,
}

impl Drop for GuardianPidFile {
    fn drop(&mut self) {
        watcher::remove_guardian_pid_if(&self.root, self.pid);
    }
}

fn build_child_command(opts: &GuardOptions) -> Command {
    let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("rw-agent-cli"));
    let mut cmd = Command::new(exe);
    cmd.arg("watch")
        .arg("--foreground")
        .arg("--root")
        .arg(&opts.root)
        .arg("--config")
        .arg(&opts.config_path);
    if opts.dry_run {
        cmd.arg("--dry-run");
    }
    if let Some(s) = &opts.source {
        cmd.arg("--source").arg(s);
    }
    if let Some(m) = opts.max_frames {
        cmd.arg("--max-frames").arg(m.to_string());
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn run_guard(opts: &GuardOptions) -> ExitOutcome {
    let root = &opts.root;
    let _ = fs::create_dir_all(watcher::state_dir(root));
    let logs = rw_core::paths::DataPaths::new(root).logs_dir();
    let _ = fs::create_dir_all(&logs);
    let logger = Logger::new(logs.join("guardian.log"), watcher::LOG_MAX_BYTES);

    // guardian pid 文件：写入 + 退出时 best-effort 删除（cmd_start 幂等判重用）
    let my_pid = std::process::id();
    if let Err(e) = watcher::write_guardian_pid(root, my_pid) {
        logger.warn(&format!("写 guardian.pid 失败: {e}"));
    }
    let _pid_guard = GuardianPidFile { root: root.clone(), pid: my_pid };

    let outcome = run_guard_loop(opts, &logger);
    // guardian 正常 Stop（paused / stop_requested / graceful+0）→ desired=false；
    // 异常退出（如 spawn_error）保留 desired=true，交给看门狗/下次 start 处理。
    if outcome.code == 0 && outcome.reason == "graceful" {
        if let Err(e) = watcher::write_desired(root, false) {
            logger.warn(&format!("写 desired_state.json 失败: {e}"));
        }
    }
    outcome
}

fn run_guard_loop(opts: &GuardOptions, logger: &Logger) -> ExitOutcome {
    let root = &opts.root;
    let settings = watcher::load_agent_settings(
        root,
        &opts.config_path,
        opts.source.clone(),
        opts.dry_run,
        opts.max_frames,
    )
    .ok();
    let (base_delay, max_delay) = match &settings {
        Some(s) => (s.restart_delay_seconds, s.max_backoff_seconds),
        None => {
            logger.warn("guardian 读取配置失败，退避用默认值");
            (2.0, 900.0)
        }
    };
    // 外部心跳（P2d）：URL 为空时 runner=None，不做任何网络请求
    let hb_cfg = settings
        .as_ref()
        .map(|s| s.heartbeat.clone())
        .unwrap_or_default();
    let _heartbeat_runner = maybe_start_heartbeat(root.to_path_buf(), hb_cfg, logger.clone());
    let healthy_seconds = 60.0;
    let mut consecutive: u32 = 0;
    let mut restarts: u64 = 0;

    loop {
        if is_paused(root) {
            append_history(root, &json!({"at_ms": rw_core::now_ms(), "event": "stop", "why": "paused", "restarts": restarts}));
            logger.info(&format!("guardian stop why=paused restarts={restarts}"));
            return ExitOutcome { code: 0, reason: "graceful".into(), detail: Some("paused".into()) };
        }
        if stop_requested(root) {
            append_history(root, &json!({"at_ms": rw_core::now_ms(), "event": "stop", "why": "stop_requested", "restarts": restarts}));
            logger.info(&format!("guardian stop why=stop_requested restarts={restarts}"));
            return ExitOutcome { code: 0, reason: "graceful".into(), detail: Some("stop_requested".into()) };
        }

        let started_ms = rw_core::now_ms();
        let t0 = Instant::now();
        let mut cmd = build_child_command(opts);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                logger.error(&format!("guardian 启动子进程失败: {e}"));
                append_history(root, &json!({"at_ms": rw_core::now_ms(), "event": "spawn_error", "error": e.to_string(), "restarts": restarts}));
                return ExitOutcome { code: 1, reason: "config_error".into(), detail: Some(e.to_string()) };
            }
        };
        let cpid = child.id();
        append_history(root, &json!({"at_ms": started_ms, "event": "spawn", "pid": cpid, "restarts": restarts}));
        logger.info(&format!("guardian spawn watch pid={cpid} restarts={restarts}"));

        let wait_res = child.wait();
        let uptime = t0.elapsed().as_secs_f64();
        let process_code = match &wait_res {
            Ok(st) => st.code().unwrap_or(-1),
            Err(_) => -1,
        };
        if let Err(e) = &wait_res {
            logger.error(&format!("guardian 等待子进程失败: {e}"));
        }
        let exit_file = read_last_exit(&watcher::last_exit_path(root))
            .filter(|e| e.at_ms >= started_ms - 1000);
        let (reason, code) = match &exit_file {
            Some(e) => (e.reason.clone(), e.code),
            None => ("crash".to_string(), process_code),
        };
        append_history(
            root,
            &json!({
                "at_ms": rw_core::now_ms(),
                "event": "child_exit",
                "pid": cpid,
                "reason": reason,
                "code": code,
                "process_code": process_code,
                "uptime_seconds": (uptime * 1000.0).round() / 1000.0,
            }),
        );
        logger.info(&format!("guardian child exit pid={cpid} reason={reason} code={code} uptime={uptime:.2}s"));

        if opts.once {
            append_history(root, &json!({"at_ms": rw_core::now_ms(), "event": "once_exit", "reason": reason, "code": code}));
            return ExitOutcome { code: 0, reason: "once".into(), detail: Some(format!("child {reason} code {code}")) };
        }

        consecutive = next_consecutive_failures(consecutive, uptime, healthy_seconds);
        let action = decide_guardian_action(
            &reason,
            code,
            is_paused(root),
            stop_requested(root),
            consecutive,
            base_delay,
            max_delay,
        );
        match action {
            GuardianAction::Stop { reason: why } => {
                append_history(root, &json!({"at_ms": rw_core::now_ms(), "event": "stop", "why": why, "restarts": restarts}));
                logger.info(&format!("guardian stop why={why} restarts={restarts}"));
                return ExitOutcome { code: 0, reason: "graceful".into(), detail: Some(why) };
            }
            GuardianAction::Restart { delay_seconds } => {
                restarts += 1;
                append_history(
                    root,
                    &json!({
                        "at_ms": rw_core::now_ms(),
                        "event": "restart",
                        "restart_count": restarts,
                        "delay_seconds": delay_seconds,
                        "reason": reason,
                        "code": code,
                    }),
                );
                logger.warn(&format!("guardian restart #{restarts} delay={delay_seconds:.2}s reason={reason} code={code}"));
                if !sleep_interruptible(root, delay_seconds) {
                    let why = if is_paused(root) { "paused" } else { "stop_requested" };
                    append_history(root, &json!({"at_ms": rw_core::now_ms(), "event": "stop", "why": why, "restarts": restarts}));
                    logger.info(&format!("guardian stop why={why} restarts={restarts}"));
                    return ExitOutcome { code: 0, reason: "graceful".into(), detail: Some(why.into()) };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::test_support::temp_root;

    #[test]
    fn graceful_exit_stops_without_restart() {
        let a = decide_guardian_action("graceful", 0, false, false, 1, 2.0, 60.0);
        assert_eq!(a, GuardianAction::Stop { reason: "graceful".into() });
        // 非 0 退出码即使 reason=graceful 也重启
        let a2 = decide_guardian_action("graceful", 1, false, false, 1, 2.0, 60.0);
        assert!(matches!(a2, GuardianAction::Restart { .. }));
    }

    #[test]
    fn crash_restarts_with_exponential_backoff_and_cap() {
        let d1 = match decide_guardian_action("camera_error", 3, false, false, 1, 2.0, 10.0) {
            GuardianAction::Restart { delay_seconds } => delay_seconds,
            other => panic!("应重启: {other:?}"),
        };
        let d2 = match decide_guardian_action("camera_error", 3, false, false, 2, 2.0, 10.0) {
            GuardianAction::Restart { delay_seconds } => delay_seconds,
            other => panic!("应重启: {other:?}"),
        };
        let d3 = match decide_guardian_action("camera_error", 3, false, false, 3, 2.0, 10.0) {
            GuardianAction::Restart { delay_seconds } => delay_seconds,
            other => panic!("应重启: {other:?}"),
        };
        let d_cap = match decide_guardian_action("panic", 101, false, false, 50, 2.0, 10.0) {
            GuardianAction::Restart { delay_seconds } => delay_seconds,
            other => panic!("应重启: {other:?}"),
        };
        assert_eq!(d1, 2.0);
        assert_eq!(d2, 4.0);
        assert_eq!(d3, 8.0);
        assert_eq!(d_cap, 10.0, "退避封顶");
    }

    #[test]
    fn paused_and_stop_request_never_restart() {
        assert_eq!(
            decide_guardian_action("camera_error", 3, true, false, 1, 2.0, 60.0),
            GuardianAction::Stop { reason: "paused".into() }
        );
        assert_eq!(
            decide_guardian_action("camera_error", 3, false, true, 1, 2.0, 60.0),
            GuardianAction::Stop { reason: "stop_requested".into() }
        );
        // paused 优先于 stop_requested
        assert_eq!(
            decide_guardian_action("graceful", 0, true, true, 0, 2.0, 60.0),
            GuardianAction::Stop { reason: "paused".into() }
        );
    }

    #[test]
    fn consecutive_failures_reset_after_healthy_run() {
        assert_eq!(next_consecutive_failures(0, 1.0, 60.0), 1);
        assert_eq!(next_consecutive_failures(3, 5.0, 60.0), 4);
        assert_eq!(next_consecutive_failures(3, 60.0, 60.0), 0, "存活够久视为健康，退避归零");
        assert_eq!(next_consecutive_failures(3, 600.0, 60.0), 0);
    }

    #[test]
    fn heartbeat_runner_skips_when_url_missing_or_zero_interval() {
        let root = temp_root("hb-none");
        let logger = Logger::new(root.join("guardian.log"), 1024);
        let cfg = rw_aux::heartbeat::HeartbeatConfig::default();
        assert!(!cfg.configured());
        assert!(maybe_start_heartbeat(root.clone(), cfg, logger.clone()).is_none(), "无 URL 不应启动心跳线程");
        let mut zero = rw_aux::heartbeat::HeartbeatConfig::default();
        zero.url = "http://127.0.0.1:9/ping".into();
        zero.interval_minutes = 0.0;
        assert!(maybe_start_heartbeat(root, zero, logger).is_none(), "间隔 0 视为关闭");
    }

    #[test]
    fn history_appends_json_lines() {
        let root = temp_root("hist");
        append_history(&root, &json!({"event": "spawn", "pid": 1}));
        append_history(&root, &json!({"event": "restart", "restart_count": 1}));
        let text = fs::read_to_string(guardian_history_path(&root)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let v0: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let v1: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v0["event"], "spawn");
        assert_eq!(v1["restart_count"], 1);
    }

    #[test]
    fn guardian_writes_pid_and_clears_desired_on_paused_stop() {
        let root = temp_root("g-paused-desired");
        watcher::write_desired(&root, true).unwrap();
        watcher::set_paused(&root).unwrap();
        let opts = GuardOptions {
            root: root.clone(),
            config_path: root.join("config.yaml"),
            dry_run: true,
            source: None,
            max_frames: None,
            once: false,
        };
        let out = run_guard(&opts);
        assert_eq!(out.code, 0);
        assert!(!watcher::read_desired(&root), "Stop(paused) → desired=false");
        assert!(watcher::read_guardian_pid(&root).is_none(), "退出应删 guardian.pid");
    }
}
