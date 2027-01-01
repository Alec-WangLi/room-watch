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


/// 纯函数：guardian 优雅退出时是否允许覆写 desired=false。
/// 停止标志（paused / stop.request）仍在 ⇒ 本次退出确由停止流程触发，允许覆写（正常 stop 流程标志必然仍在）；
/// 标志已被清（如 stop 后用户立刻 start：新 start 已清理陈旧标志并写 desired=true）⇒ 绝不覆写，
/// 防止旧 guardian 收尾把新 start 写入的 desired=true 抹掉（停启竞态收窄）。
pub fn guardian_should_overwrite_desired_on_graceful_exit(paused: bool, stop_requested_flag: bool) -> bool {
    paused || stop_requested_flag
}

pub const MIN_STALE_THRESHOLD_SECONDS: u64 = 60;
pub const STALL_CONFIRM_INTERVAL_MS: i64 = 5_000;

/// 纯函数：距上次假死确认是否已满确认间隔（None 表示尚未做过首轮确认）。
pub fn stall_check_due(last_check_ms: Option<i64>, now_ms: i64, interval_ms: i64) -> bool {
    match last_check_ms {
        Some(last) => now_ms.saturating_sub(last) >= interval_ms,
        None => false,
    }
}

/// 单次采样是否疑似子进程假死（status 入参为 `(pid, state, heartbeat_ms, started_ms)`）。
/// 仅当 `status` 存在、`pid == child_pid` 且 `state == "running"` 时按心跳距今是否超阈值（下限 60s）判定；
/// `status=None`（摄像头打不开/退避重连期间不写 status）、pid 不匹配、state 非 running 一律不误判假死。
pub fn child_stall_suspected(
    child_pid: u32,
    status: Option<(u32, &str, i64, i64)>,
    now_ms: i64,
    stale_after_seconds: u64,
) -> bool {
    let threshold_ms = stale_after_seconds.max(MIN_STALE_THRESHOLD_SECONDS) as i64 * 1000;
    match status {
        Some((pid, state, heartbeat_ms, _)) if pid == child_pid && state == "running" => {
            now_ms.saturating_sub(heartbeat_ms) > threshold_ms
        }
        _ => false,
    }
}

/// 纯函数：按连续确认语义更新 `(stall_hits, should_kill)`；非疑似样本清零连续计数。
pub fn next_stall_confirmation(
    prev_hits: u32,
    child_pid: u32,
    status: Option<(u32, &str, i64, i64)>,
    now_ms: i64,
    stale_after_seconds: u64,
    confirmations_required: u32,
) -> (u32, bool) {
    if !child_stall_suspected(child_pid, status, now_ms, stale_after_seconds) {
        return (0, false);
    }
    let hits = prev_hits.saturating_add(1);
    (hits, hits >= confirmations_required.max(1))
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

    // 单实例保护：写 guardian.pid / desired 之前先抢 guard 命名互斥体（句柄保持到 run_guard 返回）。
    // 抢锁失败直接返回 already_running：不写 desired=false、不覆盖也不注册清理胜者 guardian.pid。
    let guard_mutex_name = watcher::role_mutex_name("guard", root);
    let _guard_mutex = watcher::acquire_named_mutex(&guard_mutex_name);
    if !_guard_mutex.acquired() {
        logger.warn(&format!("guardian 互斥体已被占用 ({guard_mutex_name})，已有 guardian 在运行，退出"));
        return ExitOutcome {
            code: 0,
            reason: "already_running".into(),
            detail: Some(format!("guardian mutex held: {guard_mutex_name}")),
        };
    }

    // guardian pid 文件：写入 + 退出时 best-effort 删除（cmd_start 幂等判重用）
    let my_pid = std::process::id();
    if let Err(e) = watcher::write_guardian_pid(root, my_pid) {
        logger.warn(&format!("写 guardian.pid 失败: {e}"));
    }
    let _pid_guard = GuardianPidFile { root: root.clone(), pid: my_pid };

    let outcome = run_guard_loop(opts, &logger);
    // guardian 正常 Stop（paused / stop_requested / graceful+0）→ desired=false（仅当停止标志仍在）；
    // 异常退出（如 spawn_error）保留 desired=true，交给看门狗/下次 start 处理。
    // T8B 停启竞态收窄：若标志已被清（新 start 已认领并清理陈旧标志），绝不把 desired 覆写回 false。
    if outcome.code == 0
        && outcome.reason == "graceful"
        && guardian_should_overwrite_desired_on_graceful_exit(is_paused(root), stop_requested(root))
    {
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
    let stale_after = settings.as_ref().map(|s| s.stale_after_seconds).unwrap_or(120);
    let stall_confirmations = settings
        .as_ref()
        .and_then(|s| s.app.guardian.as_ref())
        .and_then(|g| g.get("stall_confirmations"))
        .and_then(|v| v.as_u64())
        .unwrap_or(2)
        .max(1) as u32;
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

        // 非阻塞轮询子进程：try_wait + 2s 短睡；周期检查 paused/stop（先给 watch 自行优雅退出窗口，
        // 超 5s 仍未退出再 kill），并基于子进程自己的 status.json 心跳做连续假死确认后强杀重启。
        // 注意：guardian 自身外部网络心跳在独立线程跑，绝不作为子进程健康依据。
        const POLL_INTERVAL: Duration = Duration::from_secs(2);
        const STOP_KILL_GRACE: Duration = Duration::from_secs(5);
        let mut stop_seen_at: Option<Instant> = None;
        let mut stall_hits: u32 = 0;
        let mut last_stall_check_ms: Option<i64> = None;
        let mut stalled_kill = false;
        let wait_res: std::io::Result<std::process::ExitStatus> = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) => {}
                Err(e) => break Err(e),
            }
            let paused_now = is_paused(root);
            let stop_now = stop_requested(root);
            if paused_now || stop_now {
                stall_hits = 0;
                let since = stop_seen_at.get_or_insert_with(Instant::now);
                if since.elapsed() >= STOP_KILL_GRACE {
                    logger.warn(&format!("guardian 子进程 pid={cpid} 停止/暂停后超 {STOP_KILL_GRACE:?} 未退出，强杀"));
                    let _ = child.kill();
                    break child.wait();
                }
            } else {
                stop_seen_at = None;
                let status = watcher::read_status(&watcher::status_path(root));
                let st_tuple = status.as_ref().map(|s| (s.pid, s.state.as_str(), s.heartbeat_ms, s.started_ms));
                let now_ms = rw_core::now_ms();
                let uptime_s = t0.elapsed().as_secs_f64();
                let mut do_kill = false;
                if stall_check_due(last_stall_check_ms, now_ms, STALL_CONFIRM_INTERVAL_MS) {
                    last_stall_check_ms = Some(now_ms);
                    let (hits, kill_now) = next_stall_confirmation(
                        stall_hits, cpid, st_tuple, now_ms, stale_after, stall_confirmations,
                    );
                    stall_hits = hits;
                    do_kill = kill_now;
                }
                if do_kill {
                    let stall_s = status
                        .as_ref()
                        .filter(|s| s.pid == cpid && s.heartbeat_ms > 0)
                        .map(|s| now_ms.saturating_sub(s.heartbeat_ms).max(0) as f64 / 1000.0)
                        .unwrap_or(uptime_s);
                    let stall_rounded = (stall_s * 10.0).round() / 10.0;
                    logger.warn(&format!(
                        "guardian 判定 watch 假死 pid={cpid} 心跳停滞 {stall_rounded:.1}s 连续确认 {stall_hits}/{stall_confirmations} 次，强杀重启"
                    ));
                    append_history(
                        root,
                        &json!({
                            "at_ms": now_ms,
                            "event": "stalled_kill",
                            "pid": cpid,
                            "stall_seconds": stall_rounded,
                            "confirmations": stall_hits,
                            "restarts": restarts,
                        }),
                    );
                    let _ = child.kill();
                    let wr = child.wait();
                    stalled_kill = true;
                    break wr;
                }
            }
            thread::sleep(POLL_INTERVAL);
        };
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
        let (reason, code) = if stalled_kill {
            ("stalled".to_string(), if process_code != 0 { process_code } else { 1 })
        } else {
            match &exit_file {
                Some(e) => (e.reason.clone(), e.code),
                None => ("crash".to_string(), process_code),
            }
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

    #[test]
    fn already_running_and_stalled_exit_actions_restart_not_stop() {
        let a = decide_guardian_action("already_running", 4, false, false, 1, 2.0, 60.0);
        assert!(matches!(a, GuardianAction::Restart { .. }), "watch 互斥冲突必须 Restart 带退避: {a:?}");
        let b = decide_guardian_action("stalled", 1, false, false, 1, 2.0, 60.0);
        assert!(matches!(b, GuardianAction::Restart { .. }), "stalled 强杀必须 Restart 而非 Stop: {b:?}");
        assert_ne!(ExitOutcome { code: 1, reason: "stalled".into(), detail: None }.reason, "graceful");
    }

    #[test]
    fn child_stall_detection_rules_strict_status_match() {
        let now = 10_000_000i64;
        let hb_fresh = now - 5_000;
        // 心跳新鲜 → 不疑似
        assert!(!child_stall_suspected(42, Some((42, "running", hb_fresh, now - 200_000)), now, 120));
        // 阈值内（刚好等于阈值 120s）不疑似，超过 1ms 才疑似
        assert!(!child_stall_suspected(42, Some((42, "running", now - 120_000, 1)), now, 120));
        assert!(child_stall_suspected(42, Some((42, "running", now - 120_001, 1)), now, 120));
        // 阈值下限钳制 60s：配置 5s 时心跳距今 59s 不疑似，61s 疑似
        assert!(!child_stall_suspected(42, Some((42, "running", now - 59_000, 1)), now, 5));
        assert!(child_stall_suspected(42, Some((42, "running", now - 61_000, 1)), now, 5));
        // status=None（摄像头打不开/重连中根本不写 status）即便 uptime=3600s 也不疑似
        assert!(!child_stall_suspected(42, None, now, 120));
        // st.pid != child_pid 且 status 心跳过期，即便 uptime=3600s 也不疑似
        assert!(!child_stall_suspected(42, Some((999, "running", now - 999_000, 1)), now, 120));
        assert!(!child_stall_suspected(42, Some((999, "running", hb_fresh, now - 10_000)), now, 120));
        // state != running（restarting / stopped / error）一律不疑似
        for st in ["restarting", "stopped", "error"] {
            assert!(!child_stall_suspected(42, Some((42, st, now - 999_000, 1)), now, 120), "state={st}");
        }
    }

    #[test]
    fn stall_confirmation_counter_requires_consecutive_hits() {
        let now = 10_000_000i64;
        let stale_st = || Some((42, "running", now - 300_000, 1));
        let (h1, k1) = next_stall_confirmation(0, 42, stale_st(), now, 120, 2);
        assert_eq!((h1, k1), (1, false), "第 1 次确认只计数不强杀");
        let (h2, k2) = next_stall_confirmation(h1, 42, Some((42, "running", now - 302_000, 1)), now, 120, 2);
        assert_eq!((h2, k2), (2, true), "连续第 2 次确认才强杀");
        let fresh = Some((42, "running", now - 1_000, 1));
        assert_eq!(next_stall_confirmation(h1, 42, fresh, now, 120, 2), (0, false));
        assert_eq!(next_stall_confirmation(h1, 42, None, now, 120, 2), (0, false), "status=None 清零计数");
    }

    #[test]
    fn stall_confirm_interval_not_every_poll() {
        assert_eq!(STALL_CONFIRM_INTERVAL_MS, 5_000);
        // 首次未检查过不立即判（满间隔后首次确认）
        assert!(!stall_check_due(None, 10_000, STALL_CONFIRM_INTERVAL_MS));
        // 2s 轮询间隔到时仍未满 5s → 不重复确认
        assert!(!stall_check_due(Some(10_000), 12_000, STALL_CONFIRM_INTERVAL_MS));
        assert!(!stall_check_due(Some(10_000), 14_999, STALL_CONFIRM_INTERVAL_MS));
        assert!(stall_check_due(Some(10_000), 15_000, STALL_CONFIRM_INTERVAL_MS));
    }

    #[cfg(windows)]
    #[test]
    fn run_guard_duplicate_instance_does_not_clobber_pid_or_desired() {
        let root = temp_root("guard-mutex-dup");
        let name = watcher::role_mutex_name("guard", &root);
        let _held = watcher::acquire_named_mutex(&name);
        assert!(_held.acquired());
        watcher::write_desired(&root, true).unwrap();
        watcher::write_guardian_pid(&root, 777777).unwrap();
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
        assert_eq!(out.reason, "already_running", "{out:?}");
        assert_eq!(out.code, 0);
        assert!(watcher::read_desired(&root), "重复 guard 绝不能写 desired=false");
        assert_eq!(watcher::read_guardian_pid(&root), Some(777777), "重复 guard 绝不能覆盖/删除胜者 guardian.pid");
    }
    #[test]
    fn t8b_guardian_only_overwrites_desired_when_stop_flags_present() {
        // 停止流程正常收尾（paused/stop.request 标志仍在）→ 允许写 desired=false
        assert!(guardian_should_overwrite_desired_on_graceful_exit(true, false));
        assert!(guardian_should_overwrite_desired_on_graceful_exit(false, true));
        assert!(guardian_should_overwrite_desired_on_graceful_exit(true, true));
        // 标志已被清（新 start 已认领并清理陈旧标志的竞态窗口）→ 绝不覆写 desired=false
        assert!(!guardian_should_overwrite_desired_on_graceful_exit(false, false));
    }

}
