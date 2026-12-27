//! `rw-agent-cli` 控制层：参数解析 + watch / guard / start / stop / status。
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::guardian::{self, GuardOptions};
use crate::watcher::{
    self, LastExitFile, StatusFile, WatcherOptions,
};

pub const BOOL_FLAGS: &[&str] = &["foreground", "dry-run", "once", "json", "help", "if-desired"];
pub const VALUE_OPTS: &[&str] = &["source", "max-frames", "config", "root"];

pub fn usage() -> String {
    format!(
        "rw-agent-cli {ver} — room-watch agent 控制工具\n\
\n\
用法: rw-agent-cli <command> [options]\n\
\n\
命令:\n\
  watch  [--foreground] [--dry-run] [--source SRC] [--max-frames N] [--config P] [--root DIR]\n\
         前台运行监控主循环（SRC: device:N | images:DIR | ffmpeg:FILE；默认取 camera.source 或 device:<camera.index>）\n\
  start  [同 watch 参数] [--if-desired]   后台启动 guardian（同 exe 的 guard 子命令），清除 paused/stop.request 后立即返回\n\
         已检测到 guardian/watcher 存活时幂等返回（打印 guardian already running pid=...）；\n\
         --if-desired: 仅当 desired_state.json 为 true 才启动，否则打印 start: desired=false, skip 并返回 0\n\
  stop   [--config P] [--root DIR]  写 stop.request + paused（并记 desired=false），等待 watcher 退出（≤20s）\n\
  status [--json] [--config P] [--root DIR]  读 status.json 并判定心跳/进程存活，输出在线状态与最近事件\n\
  guard  [--once] [--dry-run] [--source SRC] [--max-frames N] [--config P] [--root DIR]\n\
         守护循环：子进程异常退出按退避重启；--once 只拉起一次不重启\n\
\n\
全局:\n\
  --config P   配置文件（默认 <root>/config.yaml；相对路径按 --root 解析）\n\
  --root DIR   数据根（默认当前目录）\n\
  -h, --help   显示帮助",
        ver = crate::VERSION
    )
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedArgs {
    pub command: String,
    pub flags: Vec<String>,
    pub opts: Vec<(String, String)>,
}

impl ParsedArgs {
    pub fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }
    pub fn opt(&self, name: &str) -> Option<&str> {
        self.opts.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

/// 手写参数解析：首个非 `-` 参数为命令；`--flag` 为布尔开关；`--key value` 或 `--key=value` 为带值选项。
pub fn parse_args(args: &[String]) -> Result<ParsedArgs, String> {
    let mut command: Option<String> = None;
    let mut flags: Vec<String> = Vec::new();
    let mut opts: Vec<(String, String)> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if a == "-h" {
            flags.push("help".into());
            i += 1;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--") {
            let (name, inline) = match rest.split_once('=') {
                Some((n, v)) => (n.to_string(), Some(v.to_string())),
                None => (rest.to_string(), None),
            };
            if BOOL_FLAGS.contains(&name.as_str()) {
                if inline.is_some() {
                    return Err(format!("开关 --{name} 不接受取值"));
                }
                flags.push(name);
                i += 1;
                continue;
            }
            if VALUE_OPTS.contains(&name.as_str()) {
                let val = match inline {
                    Some(v) => {
                        i += 1;
                        v
                    }
                    None => {
                        if i + 1 >= args.len() {
                            return Err(format!("选项 --{name} 缺少取值"));
                        }
                        let v = args[i + 1].clone();
                        i += 2;
                        v
                    }
                };
                if val.is_empty() {
                    return Err(format!("选项 --{name} 取值不能为空"));
                }
                opts.push((name, val));
                continue;
            }
            return Err(format!("未知选项: {a}"));
        }
        if a.starts_with('-') {
            return Err(format!("未知选项: {a}"));
        }
        if command.is_some() {
            return Err(format!("多余的参数: {a}"));
        }
        command = Some(a.clone());
        i += 1;
    }
    Ok(ParsedArgs { command: command.unwrap_or_else(|| "help".into()), flags, opts })
}

// ---------------------------------------------------------------- pid 存活判定（Windows 原生 API）

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut core::ffi::c_void;
        fn GetExitCodeProcess(process: *mut core::ffi::c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(h, &mut code);
        CloseHandle(h);
        ok != 0 && code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
fn pid_alive(pid: u32) -> bool {
    pid > 0
}

// ---------------------------------------------------------------- status 报告

#[derive(Debug, Clone, Serialize)]
pub struct RecentEvent {
    pub id: i64,
    pub ts_ms: i64,
    pub at: String,
    pub kind: String,
    pub label: String,
    pub name: Option<String>,
    pub hits: u32,
    pub prompt: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub online: bool,
    pub state: String,
    pub pid: Option<u32>,
    pub pid_alive: bool,
    pub heartbeat_fresh: bool,
    pub heartbeat_age_seconds: Option<f64>,
    pub stale_after_seconds: u64,
    pub started_at: Option<String>,
    pub heartbeat_at: Option<String>,
    pub source: Option<String>,
    pub frames: Option<u64>,
    pub events_today: Option<u64>,
    pub last_event_at: Option<String>,
    pub last_error: Option<String>,
    pub dry_run: Option<bool>,
    pub recording: Option<bool>,
    pub paused: bool,
    pub stop_requested: bool,
    pub recent_events: Vec<RecentEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 纯函数：由 status.json + 进程存活 + 心跳阈值判定在线状态。
pub fn evaluate_status(now_ms: i64, status: Option<&StatusFile>, pid_alive: bool, stale_after_seconds: u64) -> StatusReport {
    match status {
        None => StatusReport {
            online: false,
            state: "offline".into(),
            pid: None,
            pid_alive: false,
            heartbeat_fresh: false,
            heartbeat_age_seconds: None,
            stale_after_seconds,
            started_at: None,
            heartbeat_at: None,
            source: None,
            frames: None,
            events_today: None,
            last_event_at: None,
            last_error: None,
            dry_run: None,
            recording: None,
            paused: false,
            stop_requested: false,
            recent_events: Vec::new(),
            note: Some("无 status.json（未运行或尚未写状态）".into()),
        },
        Some(st) => {
            let fresh = watcher::is_heartbeat_fresh(now_ms, st.heartbeat_ms, stale_after_seconds);
            let age = if st.heartbeat_ms > 0 {
                Some((now_ms.saturating_sub(st.heartbeat_ms) as f64 / 1000.0).max(0.0))
            } else {
                None
            };
            let online = pid_alive && fresh && st.state == "running";
            let note = if online {
                None
            } else if !pid_alive {
                Some(format!("进程不在（pid={}）", st.pid))
            } else if !fresh {
                Some(format!("心跳过期（>{stale_after_seconds}s 未更新）"))
            } else if st.state != "running" {
                Some(format!("状态为 {}（detail={:?}）", st.state, st.detail))
            } else {
                None
            };
            StatusReport {
                online,
                state: st.state.clone(),
                pid: Some(st.pid),
                pid_alive,
                heartbeat_fresh: fresh,
                heartbeat_age_seconds: age,
                stale_after_seconds,
                started_at: Some(st.started_at.clone()),
                heartbeat_at: Some(st.heartbeat_at.clone()),
                source: Some(st.source.clone()),
                frames: Some(st.frames),
                events_today: Some(st.events_today),
                last_event_at: st.last_event_at.clone(),
                last_error: st.last_error.clone(),
                dry_run: Some(st.dry_run),
                recording: Some(st.recording),
                paused: false,
                stop_requested: false,
                recent_events: Vec::new(),
                note,
            }
        }
    }
}

fn resolve_config_path(root: &Path, cfg_opt: Option<&str>) -> PathBuf {
    match cfg_opt {
        Some(c) => {
            let p = Path::new(c);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                root.join(p)
            }
        }
        None => root.join("config.yaml"),
    }
}

fn stale_after_seconds(root: &Path, config: &Path) -> u64 {
    match rw_core::load_config_with_root(config, Some(root)) {
        Ok(app) => app
            .health
            .as_ref()
            .and_then(|h| h.get("stale_after_seconds"))
            .and_then(|v| v.as_u64())
            .or_else(|| {
                app.heartbeat
                    .as_ref()
                    .and_then(|h| h.get("stale_after_seconds"))
                    .and_then(|v| v.as_u64())
            })
            .unwrap_or(120)
            .max(1),
        Err(_) => 120,
    }
}

fn outbox_db_path(root: &Path, config: &Path) -> PathBuf {
    match rw_core::load_config_with_root(config, Some(root)) {
        Ok(app) if !app.outbox.database.trim().is_empty() => PathBuf::from(app.outbox.database.trim()),
        _ => rw_core::paths::DataPaths::new(root).outbox_db(),
    }
}

fn recent_events(root: &Path, config: &Path, limit: usize) -> Vec<RecentEvent> {
    let db_path = outbox_db_path(root, config);
    if !db_path.is_file() {
        return Vec::new();
    }
    let store = match rw_core::EventStore::open(&db_path) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    store
        .list_recent(limit)
        .unwrap_or_default()
        .into_iter()
        .map(|e| RecentEvent {
            id: e.id,
            ts_ms: e.ts_ms,
            at: watcher::iso(e.ts_ms),
            kind: e.kind,
            label: e.label,
            name: e.name,
            hits: e.hits,
            prompt: e.prompt,
        })
        .collect()
}

// ---------------------------------------------------------------- 命令实现

fn parse_max_frames(p: &ParsedArgs) -> Result<Option<u64>, String> {
    match p.opt("max-frames") {
        None => Ok(None),
        Some(s) => s
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("--max-frames 需要非负整数: {s}")),
    }
}

fn forward_watch_args(p: &ParsedArgs, out: &mut Vec<String>) {
    if p.flag("dry-run") {
        out.push("--dry-run".into());
    }
    if let Some(s) = p.opt("source") {
        out.push("--source".into());
        out.push(s.to_string());
    }
    if let Some(m) = p.opt("max-frames") {
        out.push("--max-frames".into());
        out.push(m.to_string());
    }
}

#[cfg(windows)]
fn spawn_detached(exe: &Path, args: &[String]) -> Result<u32, String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // 不继承调用方句柄：避免 guardian 占住 rw-app 的 stdout/stderr 管道导致控制命令卡死。
        .inherit_handles(false)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map_err(|e| format!("启动后台进程失败: {e}"))?;
    Ok(child.id())
}

#[cfg(not(windows))]
fn spawn_detached(exe: &Path, args: &[String]) -> Result<u32, String> {
    use std::process::{Command, Stdio};
    let child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("启动后台进程失败: {e}"))?;
    Ok(child.id())
}

/// start 进入时的决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartDecision {
    /// `--if-desired` 且 desired_state=false → 不 spawn、不改文件
    SkipDesired,
    /// 仅 guardian.pid 存活 → 幂等返回
    AlreadyRunning(u32),
    /// guardian.pid 不存活但 status.json 的 watch pid 仍活（孤儿 watch）→ 先清理再 spawn guardian
    CleanOrphanWatch(u32),
    /// 正常拉起
    Spawn,
}

/// 纯函数：start 决策（仅在 guardian.pid 存活时判 AlreadyRunning；guardian 死而 watch 活判孤儿待清理）。
pub fn decide_start_from_state(
    if_desired: bool,
    desired: bool,
    guardian_pid: Option<u32>,
    guardian_pid_alive: bool,
    status_pid: Option<u32>,
    status_pid_alive: bool,
) -> StartDecision {
    if if_desired && !desired {
        return StartDecision::SkipDesired;
    }
    if let Some(gp) = guardian_pid {
        if guardian_pid_alive {
            return StartDecision::AlreadyRunning(gp);
        }
    }
    if let Some(sp) = status_pid {
        if sp != 0 && status_pid_alive {
            return StartDecision::CleanOrphanWatch(sp);
        }
    }
    StartDecision::Spawn
}

/// 纯函数：校验候选 pid 当前是否确为可清理的孤儿 watch（防 PID 复用误杀）。
pub fn is_killable_orphan_watch(
    expected_exe_name: &str,
    actual_image_path: &str,
    proc_create_ms: Option<i64>,
    status_started_ms: i64,
    status_pid_match: bool,
) -> bool {
    if !status_pid_match {
        return false;
    }
    let actual_name = actual_image_path.rsplit(['\\', '/']).next().unwrap_or("");
    if actual_name.is_empty() || !actual_name.eq_ignore_ascii_case(expected_exe_name) {
        return false;
    }
    if status_started_ms > 0 {
        if let Some(created_ms) = proc_create_ms {
            if created_ms < status_started_ms.saturating_sub(10_000) {
                return false;
            }
        }
    }
    true
}

/// 纯流程辅助：孤儿 watch 分支通过注入的终止闭包清理后再返回 Spawn（测试不碰真实进程）。
pub fn cleanup_orphan_if_needed(
    decision: StartDecision,
    kill_fn: &dyn Fn(u32) -> Result<(), String>,
) -> StartDecision {
    if let StartDecision::CleanOrphanWatch(pid) = decision {
        if let Err(e) = kill_fn(pid) {
            eprintln!("start: 清理孤儿 watch pid={pid} 失败（新 guardian 将通过互斥退避接管）: {e}");
        }
        return StartDecision::Spawn;
    }
    decision
}

/// 终止指定孤儿 watch pid：先核验镜像名（须为 expected_exe_name）与进程创建时间/pid 匹配，任一不符绝不 TerminateProcess。
#[cfg(windows)]
fn terminate_pid(pid: u32, expected_exe_name: &str, status_pid_match: bool, status_started_ms: i64) -> Result<(), String> {
    if pid == 0 || pid == std::process::id() {
        return Err(format!("拒绝终止非法或自身 pid={pid}"));
    }
    #[repr(C)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut core::ffi::c_void;
        fn TerminateProcess(process: *mut core::ffi::c_void, exit_code: u32) -> i32;
        fn QueryFullProcessImageNameW(process: *mut core::ffi::c_void, flags: u32, exe_name: *mut u16, size: *mut u32) -> i32;
        fn GetProcessTimes(process: *mut core::ffi::c_void, creation: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE, 0, pid);
        if h.is_null() {
            return Err(format!("OpenProcess(QUERY|TERMINATE) pid={pid} 失败，拒绝终止"));
        }
        let mut buf = [0u16; 1024];
        let mut len: u32 = buf.len() as u32;
        let img_ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        let image_path = if img_ok != 0 && len > 0 {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        };
        let mut c = FileTime { dw_low_date_time: 0, dw_high_date_time: 0 };
        let mut e = FileTime { dw_low_date_time: 0, dw_high_date_time: 0 };
        let mut k = FileTime { dw_low_date_time: 0, dw_high_date_time: 0 };
        let mut u = FileTime { dw_low_date_time: 0, dw_high_date_time: 0 };
        let time_ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u);
        let proc_create_ms = if time_ok != 0 {
            let ticks = ((c.dw_high_date_time as i64) << 32) | (c.dw_low_date_time as i64);
            Some(ticks / 10_000 - 11_644_473_600_000)
        } else {
            None
        };
        if image_path.is_empty() || proc_create_ms.is_none() {
            CloseHandle(h);
            return Err(format!("pid={pid} 进程信息查询失败（镜像为空或创建时间获取失败），绝不 TerminateProcess"));
        }
        if !is_killable_orphan_watch(expected_exe_name, &image_path, proc_create_ms, status_started_ms, status_pid_match) {
            CloseHandle(h);
            return Err(format!(
                "pid={pid} 非确认的孤儿 watch（镜像={image_path}），拒绝 TerminateProcess，交由新 guardian 互斥退避接管"
            ));
        }
        let ok = TerminateProcess(h, 1);
        CloseHandle(h);
        if ok == 0 {
            return Err(format!("TerminateProcess pid={pid} 失败"));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

#[cfg(not(windows))]
fn terminate_pid(_pid: u32, _expected_exe_name: &str, _status_pid_match: bool, _status_started_ms: i64) -> Result<(), String> {
    Err("非 Windows 不支持终止孤儿 watch".into())
}

pub fn decide_start(root: &Path, if_desired: bool) -> StartDecision {
    let desired = watcher::read_desired(root);
    let gpid = watcher::read_guardian_pid(root);
    let g_alive = gpid.map(pid_alive).unwrap_or(false);
    let st_pid = watcher::read_status(&watcher::status_path(root))
        .filter(|s| s.state == "running")
        .map(|s| s.pid);
    let st_alive = st_pid.map(pid_alive).unwrap_or(false);
    decide_start_from_state(if_desired, desired, gpid, g_alive, st_pid, st_alive)
}

fn cmd_start(p: &ParsedArgs, root: &Path, config: &Path) -> i32 {
    let decision = {
        let initial = decide_start(root, p.flag("if-desired"));
        let status = watcher::read_status(&watcher::status_path(root));
        cleanup_orphan_if_needed(initial, &|pid| {
            let (pid_match, started_ms) = status
                .as_ref()
                .map(|s| (s.pid == pid && s.state == "running", s.started_ms))
                .unwrap_or((false, 0));
            terminate_pid(pid, "rw-agent-cli.exe", pid_match, started_ms)
        })
    };
    match decision {
        StartDecision::SkipDesired => {
            println!("start: desired=false, skip");
            return 0;
        }
        StartDecision::AlreadyRunning(pid) => {
            if let Err(e) = watcher::write_desired(root, true) {
                eprintln!("start: 写 desired_state.json 失败: {e}");
            }
            println!("guardian already running pid={pid}");
            return 0;
        }
        StartDecision::CleanOrphanWatch(_) | StartDecision::Spawn => {} // cleanup_orphan_if_needed 已处理孤儿分支
    }
    watcher::clear_paused(root);
    watcher::clear_stop_request(root);
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("start: 无法定位当前可执行文件: {e}");
            return 1;
        }
    };
    let mut args: Vec<String> = vec![
        "guard".into(),
        "--root".into(),
        root.to_string_lossy().to_string(),
        "--config".into(),
        config.to_string_lossy().to_string(),
    ];
    forward_watch_args(p, &mut args);
    match spawn_detached(&exe, &args) {
        Ok(pid) => {
            if let Err(e) = watcher::write_desired(root, true) {
                eprintln!("start: 写 desired_state.json 失败: {e}");
            }
            println!("guardian started pid={pid} root={}", root.display());
            0
        }
        Err(e) => {
            eprintln!("start: {e}");
            1
        }
    }
}

fn cmd_stop(root: &Path) -> i32 {
    let req = match watcher::request_stop(root) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("stop: 写入 stop.request 失败: {e}");
            return 1;
        }
    };
    if let Err(e) = watcher::set_paused(root) {
        eprintln!("stop: 写入 paused 失败: {e}");
        return 1;
    }
    // 用户主动停止：记 desired=false（无论 watcher 是否在跑）
    if let Err(e) = watcher::write_desired(root, false) {
        eprintln!("stop: 写 desired_state.json 失败: {e}");
        return 1;
    }
    let st = watcher::read_status(&watcher::status_path(root));
    let running = match &st {
        Some(s) => s.state == "running" && pid_alive(s.pid),
        None => false,
    };
    if !running {
        println!("stop: 已写入 stop.request 与 paused（未检测到运行中的 watcher）");
        return 0;
    }
    let pid = st.as_ref().map(|s| s.pid).unwrap_or(0);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(ex) = watcher::read_last_exit(&watcher::last_exit_path(root)) {
            if ex.at_ms >= req.at_ms - 500 {
                println!("stop: watcher 已退出 reason={} code={} at={}", ex.reason, ex.code, ex.at);
                return 0;
            }
        }
        let cur = watcher::read_status(&watcher::status_path(root));
        let stopped_state = cur
            .as_ref()
            .map(|s| s.state == "stopped" || s.state == "error")
            .unwrap_or(false);
        if stopped_state || !pid_alive(pid) {
            println!("stop: watcher 进程已退出 pid={pid}");
            return 0;
        }
        if Instant::now() >= deadline {
            eprintln!("stop: 等待 watcher 退出超时（20s），已保留 stop.request 与 paused");
            return 1;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn build_report(root: &Path, config: &Path, with_events: bool) -> StatusReport {
    let now = rw_core::now_ms();
    let status = watcher::read_status(&watcher::status_path(root));
    let stale = stale_after_seconds(root, config);
    let alive = status.as_ref().map(|s| pid_alive(s.pid)).unwrap_or(false);
    let mut rep = evaluate_status(now, status.as_ref(), alive, stale);
    rep.paused = watcher::is_paused(root);
    rep.stop_requested = watcher::stop_requested(root);
    if with_events {
        rep.recent_events = recent_events(root, config, 5);
    }
    rep
}

fn cmd_status(root: &Path, config: &Path, json: bool) -> i32 {
    let rep = build_report(root, config, true);
    if json {
        match serde_json::to_string_pretty(&rep) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("status: 序列化失败: {e}");
                return 1;
            }
        }
        return 0;
    }
    let state_cn = if rep.online { "在线" } else { "离线" };
    println!(
        "状态: {state_cn} (state={}, online={}) pid={:?} pid_alive={}",
        rep.state, rep.online, rep.pid, rep.pid_alive
    );
    println!(
        "心跳: fresh={} age={}s threshold={}s at={}",
        rep.heartbeat_fresh,
        rep.heartbeat_age_seconds.map(|a| format!("{a:.1}")).unwrap_or_else(|| "-".into()),
        rep.stale_after_seconds,
        rep.heartbeat_at.clone().unwrap_or_else(|| "-".into())
    );
    println!("来源: {}  frames={:?}  events_today={:?}", rep.source.clone().unwrap_or_else(|| "-".into()), rep.frames, rep.events_today);
    println!("最近事件: {}", rep.last_event_at.clone().unwrap_or_else(|| "无".into()));
    if let Some(e) = &rep.last_error {
        println!("最近错误: {e}");
    }
    if let Some(n) = &rep.note {
        println!("备注: {n}");
    }
    if rep.paused {
        println!("已暂停（paused 标记存在）");
    }
    for ev in &rep.recent_events {
        println!(
            "  #{} {} {} label={} name={} hits={} prompt={}",
            ev.id,
            ev.at,
            ev.kind,
            ev.label,
            ev.name.clone().unwrap_or_else(|| "-".into()),
            ev.hits,
            ev.prompt
        );
    }
    0
}

/// CLI 入口（返回进程退出码）。
pub fn run(args: &[String]) -> i32 {
    let parsed = match parse_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("参数错误: {e}\n\n{}", usage());
            return 2;
        }
    };
    if parsed.flag("help") || parsed.command == "help" {
        println!("{}", usage());
        return 0;
    }
    let root: PathBuf = match parsed.opt("root") {
        Some(r) => PathBuf::from(r),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let config = resolve_config_path(&root, parsed.opt("config"));
    let max_frames = match parse_max_frames(&parsed) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("参数错误: {e}");
            return 2;
        }
    };
    let dry_run = parsed.flag("dry-run");

    match parsed.command.as_str() {
        "watch" => {
            let opts = WatcherOptions {
                root: root.clone(),
                config_path: config,
                source: parsed.opt("source").map(|s| s.to_string()),
                dry_run,
                max_frames,
            };
            let out = watcher::run_watcher(&opts);
            println!(
                "watch exit reason={} code={} detail={}",
                out.reason,
                out.code,
                out.detail.unwrap_or_default()
            );
            out.code
        }
        "guard" => {
            let opts = GuardOptions {
                root,
                config_path: config,
                dry_run,
                source: parsed.opt("source").map(|s| s.to_string()),
                max_frames,
                once: parsed.flag("once"),
            };
            let out = guardian::run_guard(&opts);
            println!(
                "guard exit reason={} code={} detail={}",
                out.reason,
                out.code,
                out.detail.unwrap_or_default()
            );
            out.code
        }
        "start" => cmd_start(&parsed, &root, &config),
        "stop" => cmd_stop(&root),
        "status" => cmd_status(&root, &config, parsed.flag("json")),
        other => {
            eprintln!("未知命令: {other}\n\n{}", usage());
            2
        }
    }
}

// 供集成测试/后续模块使用的简单读取辅助
pub fn read_last_exit_for(root: &Path) -> Option<LastExitFile> {
    watcher::read_last_exit(&watcher::last_exit_path(root))
}

pub fn ensure_state_dir(root: &Path) -> std::io::Result<()> {
    fs::create_dir_all(watcher::state_dir(root))
}

// ---------------------------------------------------------------- 单测

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_watch_flags_and_opts() {
        let p = parse_args(&s(&[
            "watch", "--foreground", "--dry-run", "--source", "device:1", "--max-frames", "5", "--root", "D:/x",
            "--config", "c.yaml",
        ]))
        .unwrap();
        assert_eq!(p.command, "watch");
        assert!(p.flag("foreground"));
        assert!(p.flag("dry-run"));
        assert!(!p.flag("json"));
        assert_eq!(p.opt("source"), Some("device:1"));
        assert_eq!(p.opt("max-frames"), Some("5"));
        assert_eq!(p.opt("root"), Some("D:/x"));
        assert_eq!(p.opt("config"), Some("c.yaml"));

        let p2 = parse_args(&s(&["status", "--json", "--root=D:/y"])).unwrap();
        assert_eq!(p2.command, "status");
        assert!(p2.flag("json"));
        assert_eq!(p2.opt("root"), Some("D:/y"));

        let p3 = parse_args(&s(&["guard", "--once", "positions"])).unwrap_err();
        assert!(p3.contains("多余的参数"), "{p3}");
    }

    #[test]
    fn parse_args_rejects_unknown_and_missing_values() {
        assert!(parse_args(&s(&["watch", "--bogus"])).unwrap_err().contains("未知选项"));
        assert!(parse_args(&s(&["watch", "--source"])).unwrap_err().contains("缺少取值"));
        assert!(parse_args(&s(&["watch", "--source="])).unwrap_err().contains("不能为空"));
        assert!(parse_args(&s(&["watch", "--dry-run=true"])).unwrap_err().contains("不接受取值"));
        assert!(parse_args(&s(&["-x"])).unwrap_err().contains("未知选项"));
        // 空参数 → help
        assert_eq!(parse_args(&[]).unwrap().command, "help");
        assert!(parse_args(&s(&["-h"])).unwrap().flag("help"));
    }

    #[test]
    fn status_evaluation_fresh_stale_stopped_and_missing() {
        let now = 1_800_000_000_000i64;
        let base = StatusFile {
            pid: 100,
            started_at: watcher::iso(now - 10_000),
            started_ms: now - 10_000,
            heartbeat_at: watcher::iso(now - 1_000),
            heartbeat_ms: now - 1_000,
            state: "running".into(),
            source: "images:D:/f".into(),
            frames: 42,
            events_today: 3,
            last_event_at: Some(watcher::iso(now - 2_000)),
            last_error: None,
            dry_run: true,
            recording: false,
            version: "0.1.0".into(),
            detail: None,
        };
        // 在线：心跳新鲜 + 进程存活 + running
        let r = evaluate_status(now, Some(&base), true, 120);
        assert!(r.online);
        assert!(r.note.is_none());
        assert_eq!(r.frames, Some(42));
        assert!((r.heartbeat_age_seconds.unwrap() - 1.0).abs() < 1e-6);
        // 进程不在 → 离线
        let r2 = evaluate_status(now, Some(&base), false, 120);
        assert!(!r2.online);
        assert!(r2.note.as_deref().unwrap().contains("进程不在"));
        // 心跳过期 → 离线
        let r3 = evaluate_status(now + 121_000, Some(&base), true, 120);
        assert!(!r3.online);
        assert!(!r3.heartbeat_fresh);
        assert!(r3.note.as_deref().unwrap().contains("心跳过期"));
        // 状态非 running → 离线
        let mut stopped = base.clone();
        stopped.state = "stopped".into();
        let r4 = evaluate_status(now, Some(&stopped), true, 120);
        assert!(!r4.online);
        assert_eq!(r4.state, "stopped");
        // 无 status.json → 离线
        let r5 = evaluate_status(now, None, false, 120);
        assert!(!r5.online);
        assert_eq!(r5.state, "offline");
        assert!(r5.pid.is_none());
    }

    #[test]
    fn config_path_resolution_is_relative_to_root() {
        let root = Path::new("D:/tmp/rwroot");
        assert_eq!(resolve_config_path(root, None), PathBuf::from("D:/tmp/rwroot/config.yaml"));
        assert_eq!(resolve_config_path(root, Some("conf/a.yaml")), PathBuf::from("D:/tmp/rwroot/conf/a.yaml"));
        assert_eq!(resolve_config_path(root, Some("C:/abs/a.yaml")), PathBuf::from("C:/abs/a.yaml"));
    }

    #[test]
    fn if_desired_flag_parses_and_usage_mentions_it() {
        let p = parse_args(&s(&["start", "--if-desired", "--root", "D:/x"])).unwrap();
        assert_eq!(p.command, "start");
        assert!(p.flag("if-desired"));
        assert_eq!(p.opt("root"), Some("D:/x"));
        assert!(usage().contains("--if-desired"), "{}", usage());
        assert!(parse_args(&s(&["start", "--if-desired=1"])).unwrap_err().contains("不接受取值"));
    }

    #[test]
    fn decide_start_skips_when_if_desired_and_desired_false() {
        let root = crate::pipeline::test_support::temp_root("start-skip");
        watcher::write_desired(&root, false).unwrap();
        assert_eq!(decide_start(&root, true), StartDecision::SkipDesired);
        assert_eq!(decide_start(&root, false), StartDecision::Spawn, "非 --if-desired 照常 spawn 判定");
        watcher::write_desired(&root, true).unwrap();
        assert_eq!(decide_start(&root, true), StartDecision::Spawn);
        assert_eq!(decide_start(&root, false), StartDecision::Spawn, "缺失 guardian/status 时 spawn");
    }

    #[test]
    fn decide_start_detects_running_guardian_pid_and_status() {
        let root = crate::pipeline::test_support::temp_root("start-dup");
        let me = std::process::id();
        assert_eq!(decide_start(&root, false), StartDecision::Spawn);
        watcher::write_guardian_pid(&root, me).unwrap();
        assert_eq!(decide_start(&root, false), StartDecision::AlreadyRunning(me));
        watcher::write_guardian_pid(&root, u32::MAX).unwrap();
        assert_eq!(decide_start(&root, false), StartDecision::Spawn, "死 pid → spawn");
        watcher::remove_guardian_pid_if(&root, u32::MAX);
        let st = StatusFile { pid: me, state: "running".into(), ..Default::default() };
        watcher::write_status(&watcher::status_path(&root), &st).unwrap();
        assert_eq!(decide_start(&root, false), StartDecision::CleanOrphanWatch(me), "guardian 死而 watch 活 → 孤儿 watch 待清理后 spawn");
        let st2 = StatusFile { pid: me, state: "stopped".into(), ..Default::default() };
        watcher::write_status(&watcher::status_path(&root), &st2).unwrap();
        assert_eq!(decide_start(&root, false), StartDecision::Spawn, "state!=running → spawn");
    }

    #[test]
    fn cmd_start_if_desired_skip_writes_nothing_and_returns_zero() {
        let root = crate::pipeline::test_support::temp_root("start-ifd");
        let cfg = root.join("config.yaml");
        watcher::write_desired(&root, false).unwrap();
        let before = fs::read_to_string(watcher::desired_state_path(&root)).unwrap();
        let p = parse_args(&s(&["start", "--if-desired", "--root", &root.to_string_lossy()])).unwrap();
        assert_eq!(cmd_start(&p, &root, &cfg), 0);
        assert_eq!(fs::read_to_string(watcher::desired_state_path(&root)).unwrap(), before, "不改 desired_state.json");
        assert!(watcher::read_guardian_pid(&root).is_none(), "不 spawn guardian");
        assert!(!watcher::paused_path(&root).exists());
        assert!(!watcher::stop_request_path(&root).exists());
    }

    #[test]
    fn cmd_start_idempotent_when_guardian_alive_keeps_desired_true() {
        let root = crate::pipeline::test_support::temp_root("start-dup2");
        let cfg = root.join("config.yaml");
        let me = std::process::id();
        watcher::write_guardian_pid(&root, me).unwrap();
        watcher::write_desired(&root, true).unwrap();
        let p = parse_args(&s(&["start", "--if-desired", "--root", &root.to_string_lossy()])).unwrap();
        assert_eq!(cmd_start(&p, &root, &cfg), 0);
        assert!(watcher::read_desired(&root), "幂等命中保持 desired=true");
        assert_eq!(watcher::read_guardian_pid(&root), Some(me), "不覆盖 guardian.pid / 不 spawn");
    }

    #[test]
    fn decide_start_orphan_watch_pure_rules() {
        let gp = Some(1001);
        let sp = Some(2002);
        assert_eq!(decide_start_from_state(true, false, gp, false, sp, true), StartDecision::SkipDesired);
        assert_eq!(decide_start_from_state(false, true, gp, true, sp, true), StartDecision::AlreadyRunning(1001),
            "guardian 存活时 watch 存活不视为孤儿");
        assert_eq!(decide_start_from_state(false, true, gp, false, sp, true), StartDecision::CleanOrphanWatch(2002));
        assert_eq!(decide_start_from_state(true, true, None, false, sp, true), StartDecision::CleanOrphanWatch(2002));
        assert_eq!(decide_start_from_state(false, true, Some(u32::MAX), false, Some(u32::MAX - 1), false), StartDecision::Spawn);
        assert_eq!(decide_start_from_state(false, true, None, false, None, false), StartDecision::Spawn);
    }

    #[test]
    fn cleanup_orphan_calls_only_injected_killer() {
        let killed = std::cell::RefCell::new(Vec::new());
        let fake_kill = |pid: u32| -> Result<(), String> {
            killed.borrow_mut().push(pid);
            Ok(())
        };
        assert_eq!(cleanup_orphan_if_needed(StartDecision::CleanOrphanWatch(2002), &fake_kill), StartDecision::Spawn);
        assert_eq!(killed.borrow().as_slice(), &[2002], "只对孤儿 pid 调一次终止闭包");
        assert_eq!(cleanup_orphan_if_needed(StartDecision::AlreadyRunning(1001), &fake_kill), StartDecision::AlreadyRunning(1001));
        assert_eq!(cleanup_orphan_if_needed(StartDecision::SkipDesired, &fake_kill), StartDecision::SkipDesired);
        assert_eq!(cleanup_orphan_if_needed(StartDecision::Spawn, &fake_kill), StartDecision::Spawn);
        assert_eq!(killed.borrow().as_slice(), &[2002], "非孤儿分支绝不调终止闭包");
    }

    #[test]
    fn orphan_watch_kill_identity_and_time_guard() {
        let start = 1_700_000_000_000i64;
        // 正例：同名（含路径分隔符与大小写差异）+ pid/state 匹配 + 创建时间接近
        assert!(is_killable_orphan_watch("rw-agent-cli.exe", r"C://app//rw-agent-cli.exe", Some(start + 1000), start, true));
        assert!(is_killable_orphan_watch("rw-agent-cli.exe", "C:/app/RW-Agent-CLI.EXE", Some(start), start, true));
        assert!(is_killable_orphan_watch("rw-agent-cli.exe", "rw-agent-cli.exe", None, start, true));
        // 创建时间允许 10s 误差边界
        assert!(is_killable_orphan_watch("rw-agent-cli.exe", "rw-agent-cli.exe", Some(start - 10_000), start, true));
        // started_ms <= 0 时不启用时间校验但仍须过镜像名
        assert!(is_killable_orphan_watch("rw-agent-cli.exe", "rw-agent-cli.exe", Some(1), 0, true));
        // 反例：别的程序（PID 复用为 chrome/bash）一律拒绝
        assert!(!is_killable_orphan_watch("rw-agent-cli.exe", r"C://Program Files//Google//chrome.exe", Some(start), start, true));
        assert!(!is_killable_orphan_watch("rw-agent-cli.exe", r"D://Git//bash.exe", Some(start), start, true));
        // 反例：空路径（镜像查询失败）拒绝
        assert!(!is_killable_orphan_watch("rw-agent-cli.exe", "", Some(start), start, true));
        // 反例：创建时间早于 status.started_ms 超 10s（旧进程残留/复用）拒绝
        assert!(!is_killable_orphan_watch("rw-agent-cli.exe", "rw-agent-cli.exe", Some(start - 10_001), start, true));
        // 反例：started_ms<=0 也不能放行非目标镜像
        assert!(!is_killable_orphan_watch("rw-agent-cli.exe", "chrome.exe", Some(1), 0, true));
        // 反例：pid / state 不匹配拒绝
        assert!(!is_killable_orphan_watch("rw-agent-cli.exe", "rw-agent-cli.exe", Some(start), start, false));
    }

    #[test]
    fn cmd_stop_writes_desired_false() {
        let root = crate::pipeline::test_support::temp_root("stop-desired");
        watcher::write_desired(&root, true).unwrap();
        // 未检测到运行中的 watcher 也照样写 desired=false
        assert_eq!(cmd_stop(&root), 0);
        assert!(!watcher::read_desired(&root), "stop 写 desired=false");
        assert!(watcher::stop_requested(&root) && watcher::is_paused(&root));
    }
}
