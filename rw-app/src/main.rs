// room-watch desktop shell (P3c): Tauri 2 window + thin command wrappers.
// All logic lives in lib.rs (rw_app) so it can be unit tested without a webview.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State};

use rw_app::updater::{self, UpdateInfo, UpdateProgress};
use rw_app::{
    app_info_impl, autostart_status_impl, ensure_default_autostart, enroll_owner_impl,
    get_settings_impl, list_cameras_impl, list_captures_impl,
    list_people_impl, mark_person_impl, normalize_lexical, probe_camera_selection_impl, run_status,
    save_settings_impl, set_autostart_impl, single_instance_event_name, single_instance_mutex_name,
    start_monitor_if_desired_impl, start_monitor_impl, stop_monitor_impl, test_notify_impl,
    tray_autostart_mode, vision_summary_impl, AppInfo, AppState, AutostartResult,
    CameraListResult, CaptureDay, ControlResult, EnrollOwnerResult, EventRow, MarkPersonReq,
    MarkResult, MaskedSettings, NotifyTestResult, PeoplePayload, ProbeCameraResult,
    SettingsPatch, StatusPayload, VisionSummary, EventFilter, list_events_filtered_impl,
    list_event_ids_impl, preview_delete_events_impl, delete_events_impl, get_storage_stats_impl,
    run_auto_cleanup_now_impl, event_by_id_impl, DeletePreviewDto, DeleteSummaryDto, StorageStatsDto, CleanupRunDto,
};

/// 点 X 默认只隐藏到托盘；只有托盘「退出」、更新安装、自检退出才置 true 放行关闭。
static ALLOW_EXIT: AtomicBool = AtomicBool::new(false);
/// 持有托盘句柄到进程退出，避免引用计数归零移除托盘图标。
static TRAY_ICON: OnceLock<TrayIcon> = OnceLock::new();
/// 启动时 `start --if-desired` 后台线程句柄：退出并停止监控/安装更新前须先 join，避免晚到写入 desired 竞态。
static START_MONITOR_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

fn join_start_monitor_thread() {
    let handle = START_MONITOR_THREAD.lock().ok().and_then(|mut slot| slot.take());
    if let Some(h) = handle {
        let _ = h.join();
    }
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

fn resolve_root() -> Result<PathBuf, String> {
    let args: Vec<String> = std::env::args().collect();
    let env_root = std::env::var("RW_ROOT").ok();
    let exe = std::env::current_exe().ok();
    if let Some(p) = rw_app::resolve_root_from(&args, env_root.as_deref(), exe.as_deref()) {
        return Ok(p);
    }
    std::env::current_dir().map_err(|e| format!("无法获取当前目录：{e}"))
}

// ---------------------------------------------------------------- commands

#[tauri::command]
async fn get_status(state: State<'_, AppState>) -> Result<StatusPayload, String> {
    let st = state.inner().clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || run_status(&st)).await {
        Ok(p) => p,
        Err(e) => StatusPayload::err(format!("状态查询异常：{e}")),
    })
}

#[tauri::command]
async fn list_events(
    state: State<'_, AppState>, limit: u32, offset: u32, filter: Option<EventFilter>,
) -> Result<Vec<EventRow>, String> {
    let st = state.inner().clone();
    match tauri::async_runtime::spawn_blocking(move || list_events_filtered_impl(&st, limit, offset, filter)).await {
        Ok(r) => r,
        Err(e) => Err(format!("事件查询异常：{e}")),
    }
}

#[tauri::command]
async fn list_event_ids(
    state: State<'_, AppState>, filter: Option<EventFilter>, limit: Option<u32>,
) -> Result<Vec<i64>, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || list_event_ids_impl(&st, filter, limit))
        .await.map_err(|e| format!("事件 ID 查询异常：{e}"))?
}

#[tauri::command]
async fn preview_delete_events(
    state: State<'_, AppState>, event_ids: Vec<i64>,
) -> Result<DeletePreviewDto, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || preview_delete_events_impl(&st, event_ids))
        .await.map_err(|e| format!("删除预览异常：{e}"))?
}

#[tauri::command]
async fn delete_events(
    state: State<'_, AppState>, event_ids: Vec<i64>, delete_photos: bool, delete_videos: bool,
) -> Result<DeleteSummaryDto, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || delete_events_impl(&st, event_ids, delete_photos, delete_videos))
        .await.map_err(|e| format!("删除事件异常：{e}"))?
}

#[tauri::command]
async fn get_storage_stats(state: State<'_, AppState>) -> Result<StorageStatsDto, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || get_storage_stats_impl(&st))
        .await.map_err(|e| format!("存储统计异常：{e}"))?
}

#[tauri::command]
async fn run_auto_cleanup_now(state: State<'_, AppState>) -> Result<CleanupRunDto, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || run_auto_cleanup_now_impl(&st))
        .await.map_err(|e| format!("立即清理异常：{e}"))?
}

#[tauri::command]
async fn list_captures(state: State<'_, AppState>, limit: u32) -> Result<Vec<CaptureDay>, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || list_captures_impl(&st, limit))
        .await
        .map_err(|e| format!("读取相册异常：{e}"))?
}

#[tauri::command]
async fn get_event_by_id(state: State<'_, AppState>, id: i64) -> Result<Option<EventRow>, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || event_by_id_impl(&st, id))
        .await
        .map_err(|e| format!("查询事件异常：{e}"))?
}

#[tauri::command]
async fn get_vision_summary(state: State<'_, AppState>) -> Result<VisionSummary, String> {
    let st = state.inner().clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || vision_summary_impl(&st)).await {
        Ok(v) => v,
        Err(e) => VisionSummary {
            available: false,
            stranger_pending: 0,
            strangers: Vec::new(),
            error: Some(format!("识别摘要异常：{e}")),
        },
    })
}

#[tauri::command]
async fn app_info(state: State<'_, AppState>) -> Result<AppInfo, String> {
    let st = state.inner().clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || app_info_impl(&st)).await {
        Ok(v) => v,
        Err(e) => AppInfo {
            root: String::new(),
            config_path: String::new(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            config_loaded: false,
            config_error: Some(format!("app_info 异常：{e}")),
            selftest_page: None,
            selftest: false,
            installed_layout: true,
        },
    })
}

#[tauri::command]
async fn list_people(state: State<'_, AppState>) -> Result<PeoplePayload, String> {
    let st = state.inner().clone();
    match tauri::async_runtime::spawn_blocking(move || list_people_impl(&st)).await {
        Ok(v) => Ok(v),
        Err(e) => Err(format!("人物查询异常：{e}")),
    }
}

#[tauri::command]
async fn mark_person(state: State<'_, AppState>, req: MarkPersonReq) -> Result<MarkResult, String> {
    let st = state.inner().clone();
    match tauri::async_runtime::spawn_blocking(move || mark_person_impl(&st, &req)).await {
        Ok(r) => r,
        Err(e) => Err(format!("人物操作异常：{e}")),
    }
}

#[tauri::command]
async fn get_person_detail(
    state: State<'_, AppState>,
    person_id: i64,
    cluster_id: i64,
) -> Result<rw_app::people::PersonDetailDto, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || rw_app::people::get_person_detail_impl(&st, person_id, cluster_id))
        .await
        .map_err(|e| format!("人物详情查询异常：{e}"))?
}

#[tauri::command]
async fn get_owner_detail(
    state: State<'_, AppState>,
) -> Result<rw_app::people::PersonDetailDto, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || rw_app::people::get_owner_detail_impl(&st))
        .await
        .map_err(|e| format!("本人详情查询异常：{e}"))?
}

#[tauri::command]
async fn set_person_avatar(
    state: State<'_, AppState>,
    person_id: i64,
    cluster_id: i64,
    face_path: String,
    lock: bool,
) -> Result<rw_app::people::PersonDetailDto, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || rw_app::people::set_person_avatar_impl(&st, person_id, cluster_id, &face_path, lock))
        .await
        .map_err(|e| format!("设置头像异常：{e}"))?
}

#[tauri::command]
async fn rename_person(
    state: State<'_, AppState>,
    person_id: i64,
    new_name: String,
) -> Result<rw_app::people::RenamePersonResult, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || rw_app::people::rename_person_impl(&st, person_id, &new_name))
        .await
        .map_err(|e| format!("重命名异常：{e}"))?
}

#[tauri::command]
async fn merge_person(
    state: State<'_, AppState>,
    source_person_id: i64,
    source_cluster_id: i64,
    target_person_id: i64,
    target_cluster_id: i64,
) -> Result<rw_app::people::MergePersonResult, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        rw_app::people::merge_person_impl(&st, source_person_id, source_cluster_id, target_person_id, target_cluster_id)
    })
    .await
    .map_err(|e| format!("合并人物异常：{e}"))?
}

#[tauri::command]
async fn get_person_voice_rule(
    state: State<'_, AppState>,
    name: Option<String>,
    kind: String,
    cluster_id: Option<i64>,
) -> Result<rw_app::voice_rules::PersonVoiceRuleView, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || rw_app::people::get_person_voice_rule_impl(&st, name, kind, cluster_id))
        .await
        .map_err(|e| format!("查询人物语音规则异常：{e}"))?
}

#[tauri::command]
async fn save_person_voice_rule(
    state: State<'_, AppState>,
    name: Option<String>,
    kind: String,
    cluster_id: Option<i64>,
    text: String,
    cooldown_seconds: Option<u64>,
    enabled: bool,
    remove: bool,
) -> Result<rw_app::voice_rules::PersonVoiceRuleView, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        rw_app::people::save_person_voice_rule_impl(&st, name, kind, cluster_id, text, cooldown_seconds, enabled, remove)
    })
    .await
    .map_err(|e| format!("保存人物语音规则异常：{e}"))?
}

#[tauri::command]
async fn preview_voice(state: State<'_, AppState>, text: String) -> Result<String, String> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || rw_app::people::preview_voice_with_tool(&st, &text))
        .await
        .map_err(|e| format!("试听异常：{e}"))?
}

#[tauri::command]
async fn get_settings(state: State<'_, AppState>) -> Result<MaskedSettings, String> {
    let st = state.inner().clone();
    match tauri::async_runtime::spawn_blocking(move || get_settings_impl(&st)).await {
        Ok(r) => r,
        Err(e) => Err(format!("设置读取异常：{e}")),
    }
}

#[tauri::command]
async fn save_settings(state: State<'_, AppState>, req: SettingsPatch) -> Result<MaskedSettings, String> {
    let st = state.inner().clone();
    match tauri::async_runtime::spawn_blocking(move || save_settings_impl(&st, &req)).await {
        Ok(r) => r,
        Err(e) => Err(format!("设置保存异常：{e}")),
    }
}

#[tauri::command]
async fn test_notify(state: State<'_, AppState>, channel: String, send: bool) -> Result<NotifyTestResult, String> {
    let st = state.inner().clone();
    let ch_fallback = channel.clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || test_notify_impl(&st, &channel, send)).await {
        Ok(r) => r,
        Err(e) => NotifyTestResult { ok: false, channel: ch_fallback, sent: send, output: String::new(), error: Some(format!("测试通知异常：{e}")) },
    })
}

#[tauri::command]
async fn start_monitor(state: State<'_, AppState>) -> Result<ControlResult, String> {
    let st = state.inner().clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || start_monitor_impl(&st)).await {
        Ok(r) => r,
        Err(e) => ControlResult { ok: false, message: "启动监控异常".into(), output: String::new(), error: Some(e.to_string()) },
    })
}

#[tauri::command]
async fn stop_monitor(state: State<'_, AppState>) -> Result<ControlResult, String> {
    let st = state.inner().clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || stop_monitor_impl(&st)).await {
        Ok(r) => r,
        Err(e) => ControlResult { ok: false, message: "停止监控异常".into(), output: String::new(), error: Some(e.to_string()) },
    })
}

#[tauri::command]
async fn autostart_status(state: State<'_, AppState>) -> Result<AutostartResult, String> {
    let st = state.inner().clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || autostart_status_impl(&st)).await {
        Ok(r) => r,
        Err(e) => AutostartResult { ok: false, message: "读取开机自启异常".into(), error: Some(e.to_string()), ..Default::default() },
    })
}

#[tauri::command]
async fn set_autostart(state: State<'_, AppState>, enable: bool) -> Result<AutostartResult, String> {
    let st = state.inner().clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || set_autostart_impl(&st, enable)).await {
        Ok(r) => r,
        Err(e) => AutostartResult { ok: false, message: "设置开机自启异常".into(), error: Some(e.to_string()), ..Default::default() },
    })
}

#[tauri::command]
async fn list_cameras(state: State<'_, AppState>) -> Result<CameraListResult, String> {
    let st = state.inner().clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || list_cameras_impl(&st)).await {
        Ok(r) => r,
        Err(e) => CameraListResult {
            ok: false,
            videos: Vec::new(),
            audios: Vec::new(),
            error: Some(format!("设备枚举异常：{e}")),
        },
    })
}

#[tauri::command]
async fn probe_camera(state: State<'_, AppState>, device: Option<u32>, source: Option<String>) -> Result<ProbeCameraResult, String> {
    let st = state.inner().clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || probe_camera_selection_impl(&st, device, source.as_deref())).await {
        Ok(r) => r,
        Err(e) => ProbeCameraResult {
            ok: false,
            image_path: None,
            message: "抓拍异常".into(),
            error: Some(format!("抓拍异常：{e}")),
        },
    })
}

#[tauri::command(rename_all = "snake_case")]
async fn enroll_owner(
    state: State<'_, AppState>,
    name: String,
    image_path: Option<String>,
    use_camera: bool,
    device: Option<u32>,
) -> Result<EnrollOwnerResult, String> {
    let st = state.inner().clone();
    Ok(match tauri::async_runtime::spawn_blocking(move || {
        enroll_owner_impl(&st, &name, image_path.as_deref(), use_camera, device)
    })
    .await
    {
        Ok(r) => r,
        Err(e) => EnrollOwnerResult {
            ok: false,
            message: "注册异常".into(),
            templates_added: 0,
            error: Some(format!("注册异常：{e}")),
        },
    })
}

/// Fallback for videos WebView2 cannot play: open with the system default
/// player via ShellExecuteW（不经命令解释器），仅允许 canonicalize 后位于媒体白名单根目录下的常见视频文件。
pub(crate) fn validate_open_video_path(raw: &str, allowed_dirs: &[PathBuf]) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("视频路径为空或含非法字符".into());
    }
    let cand = fs::canonicalize(trimmed).map_err(|e| format!("视频文件不存在或路径无法解析：{e}"))?;
    if !cand.is_file() {
        return Err("目标不是普通文件".into());
    }
    let ext_ok = cand
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| matches!(s.to_ascii_lowercase().as_str(), "mp4" | "mkv" | "mov" | "avi"))
        .unwrap_or(false);
    if !ext_ok {
        return Err("只允许打开常见视频文件（mp4/mkv/mov/avi）".into());
    }
    let mut canon_roots = Vec::new();
    for d in allowed_dirs {
        if let Ok(c) = fs::canonicalize(d) {
            canon_roots.push(c);
        }
    }
    if !canon_roots.iter().any(|r| cand.strip_prefix(r).is_ok()) {
        return Err("只允许打开媒体白名单目录（captures 等）下的视频文件".into());
    }
    Ok(cand)
}

#[tauri::command]
fn open_video(path: String, state: State<'_, AppState>) -> Result<String, String> {
    let raw = Path::new(&path);
    let candidate = if raw.is_absolute() { raw.to_path_buf() } else { state.root.join(raw) };
    let canon = validate_open_video_path(&candidate.to_string_lossy(), &state.allowed_media_dirs())?;
    open_with_shell(&canon)?;
    Ok("已用系统默认播放器打开".into())
}

#[cfg(windows)]
fn open_with_shell(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            lpOperation: *const u16,
            lpFile: *const u16,
            lpParameters: *const u16,
            lpDirectory: *const u16,
            nShowCmd: i32,
        ) -> isize;
    }
    // ShellExecuteW 不接受 \\?\ verbatim 前缀，去掉前缀得到常规盘符/UNC 路径
    let s = path.to_string_lossy();
    let clean = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.to_string()
    };
    let wide: Vec<u16> = std::ffi::OsStr::new(clean.as_str()).encode_wide().collect();
    if wide.iter().any(|&c| c == 0) {
        return Err("路径包含内嵌 NUL 字符，拒绝打开".into());
    }
    let mut path_z = wide;
    path_z.push(0);
    let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    // SW_SHOWNORMAL = 1；返回值 HINSTANCE 整数 > 32 为成功
    let r = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            path_z.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    };
    if r > 32 {
        Ok(())
    } else {
        Err(format!("系统默认播放器打开失败（ShellExecuteW 错误码 {r}）"))
    }
}

#[cfg(not(windows))]
fn open_with_shell(_path: &Path) -> Result<(), String> {
    Err("当前平台不支持 ShellExecuteW 打开".into())
}

#[tauri::command]
fn ui_ready(payload: serde_json::Value, app: AppHandle) -> Result<String, String> {
    let ready_file = std::env::var("RW_UI_READY_FILE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let selftest = std::env::var("RW_UI_SELFTEST").map(|v| v == "1").unwrap_or(false)
        || std::env::args().any(|a| a == "--selftest");

    let ts = now_ms();
    if let Some(raw) = ready_file {
        let path = PathBuf::from(&raw);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create_dir_all {}: {e}", parent.display()))?;
            }
        }
        let body = serde_json::to_string_pretty(&payload).map_err(|e| format!("serialize payload: {e}"))?;
        fs::write(&path, &body).map_err(|e| format!("write {}: {e}", path.display()))?;

        let log_path = path.with_extension("log");
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
            let _ = writeln!(
                f,
                "{ts} ui_ready ok selftest={selftest} bytes={} file={}",
                body.len(),
                path.display()
            );
        }
    }

    if selftest {
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            ALLOW_EXIT.store(true, Ordering::SeqCst);
            handle.exit(0);
        });
    }
    Ok("ok".to_owned())
}

fn selftest_active() -> bool {
    std::env::var_os("RW_UI_SELFTEST").is_some() || std::env::args().any(|a| a == "--selftest")
}

/// 显示、还原并聚焦主窗口（托盘菜单 / 左键托盘 / 第二实例唤出共用）。
fn show_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if let Err(e) = win.show() {
            eprintln!("room-watch: 显示主窗口失败：{e}");
        }
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
}

#[cfg(windows)]
fn wide_null(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// 单实例：`Local\room-watch-app-<root hash>` 命名互斥体。
/// 已有实例 → 触发 `Local\room-watch-show-<hash>` 自动复位事件唤出已有窗口后退出 0。
/// 句柄存进静态变量，保持到进程退出（不主动 CloseHandle）。
#[cfg(windows)]
fn acquire_single_instance(root: &Path) {
    use std::sync::atomic::AtomicUsize;
    static MUTEX_HANDLE: AtomicUsize = AtomicUsize::new(0);
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(attrs: *mut core::ffi::c_void, initial_owner: i32, name: *const u16) -> *mut core::ffi::c_void;
        fn CreateEventW(attrs: *mut core::ffi::c_void, manual_reset: i32, initial_state: i32, name: *const u16) -> *mut core::ffi::c_void;
        fn SetEvent(h: *mut core::ffi::c_void) -> i32;
        fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
        fn GetLastError() -> u32;
    }
    let name_utf16 = wide_null(&single_instance_mutex_name(root));
    unsafe {
        let h = CreateMutexW(std::ptr::null_mut(), 0, name_utf16.as_ptr());
        if h.is_null() {
            eprintln!("room-watch: CreateMutexW 失败，跳过单实例检查");
            return;
        }
        MUTEX_HANDLE.store(h as usize, Ordering::SeqCst);
        if GetLastError() == 183 {
            let ev_name = wide_null(&single_instance_event_name(root));
            // bManualReset=0（自动复位）、初始无信号；已存在则直接打开
            let ev = CreateEventW(std::ptr::null_mut(), 0, 0, ev_name.as_ptr());
            if !ev.is_null() {
                let _ = SetEvent(ev);
                let _ = CloseHandle(ev);
            } else {
                eprintln!("room-watch: CreateEventW 唤出事件失败");
            }
            eprintln!("room-watch: 已有实例在运行（root={}），已发送唤出信号并退出", root.display());
            std::process::exit(0);
        }
    }
}

#[cfg(not(windows))]
fn acquire_single_instance(_root: &Path) {}

/// 第一实例后台监听唤出事件：收到信号显示并聚焦主窗口；超时循环休眠，进程退出自然结束。
#[cfg(windows)]
fn spawn_show_event_listener(app: &AppHandle, root: &Path) {
    const WAIT_OBJECT_0: u32 = 0;
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateEventW(attrs: *mut core::ffi::c_void, manual_reset: i32, initial_state: i32, name: *const u16) -> *mut core::ffi::c_void;
        fn WaitForSingleObject(h: *mut core::ffi::c_void, timeout_ms: u32) -> u32;
    }
    let name = wide_null(&single_instance_event_name(root));
    let handle = app.clone();
    std::thread::spawn(move || unsafe {
        let h = CreateEventW(std::ptr::null_mut(), 0, 0, name.as_ptr());
        if h.is_null() {
            eprintln!("room-watch: 创建唤出监听事件失败");
            return;
        }
        loop {
            if WaitForSingleObject(h, 1000) == WAIT_OBJECT_0 {
                show_main_window(&handle);
            }
        }
    });
}

#[cfg(not(windows))]
fn spawn_show_event_listener(_app: &AppHandle, _root: &Path) {}

fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let open_i = MenuItem::with_id(app, "open_ui", "打开主界面", true, None::<&str>)?;
    let start_i = MenuItem::with_id(app, "start_monitor", "开启监控", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit_ui_i = MenuItem::with_id(app, "quit_ui", "退出界面（后台监控继续）", true, None::<&str>)?;
    let quit_all_i = MenuItem::with_id(app, "quit_all", "退出并停止监控", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open_i, &start_i, &sep, &quit_ui_i, &quit_all_i])?;
    let icon = match app.default_window_icon().cloned() {
        Some(i) => i,
        None => tauri::image::Image::from_bytes(include_bytes!("../icons/icon.ico"))?,
    };
    let tray = TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .tooltip("room-watch 房间监控")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open_ui" => show_main_window(app),
            "start_monitor" => {
                let app2 = app.clone();
                std::thread::spawn(move || {
                    let st = app2.state::<AppState>();
                    let r = start_monitor_impl(st.inner());
                    if !r.ok {
                        eprintln!("room-watch: 托盘开启监控失败：{:?}", r.error);
                    }
                });
            }
            "quit_ui" => {
                ALLOW_EXIT.store(true, Ordering::SeqCst);
                app.exit(0);
            }
            "quit_all" => {
                ALLOW_EXIT.store(true, Ordering::SeqCst);
                let app2 = app.clone();
                std::thread::spawn(move || {
                    join_start_monitor_thread();
                    let st = app2.state::<AppState>();
                    let r = stop_monitor_impl(st.inner());
                    if !r.ok {
                        eprintln!("room-watch: 退出前停止监控失败（仍退出界面）：{:?}", r.error);
                    }
                    app2.exit(0);
                });
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    let _ = TRAY_ICON.set(tray);
    Ok(())
}

// ---------------------------------------------------------------- updates (F7-B2)

#[tauri::command]
async fn check_update(state: State<'_, AppState>) -> Result<UpdateInfo, String> {
    let st = state.inner().clone();
    let cur = st.version.clone();
    match tauri::async_runtime::spawn_blocking(move || updater::check_update_blocking(&cur)).await {
        Ok(r) => r,
        Err(e) => Err(format!("检查更新异常：{e}")),
    }
}

#[tauri::command(rename_all = "snake_case")]
fn download_update(
    app: AppHandle,
    state: State<'_, AppState>,
    asset_url: String,
    asset_name: String,
    version: String,
    expected_sha256: Option<String>,
) -> Result<(), String> {
    updater::validate_download_request(&asset_url, &asset_name)?;
    let expected_norm = match expected_sha256.as_deref() {
        Some(raw) => Some(updater::normalize_expected_sha256(raw)?),
        None => None,
    };
    {
        let p = state.update_progress.lock().map_err(|_| "进度状态锁损坏".to_string())?;
        if p.status == "downloading" {
            return Err("正在下载中".into());
        }
    }
    let progress = state.update_progress.clone();
    let root = state.root.clone();
    std::thread::spawn(move || {
        let app_handle = app.clone();
        let emit = |p: &UpdateProgress| {
            let _ = app_handle.emit("update-progress", p);
        };
        if let Err(e) = updater::run_download_blocking_with_sha256(
            &progress,
            &root,
            &asset_url,
            &asset_name,
            &version,
            expected_norm.as_deref(),
            emit,
        ) {
            eprintln!("room-watch: 下载更新失败：{e}");
        }
    });
    Ok(())
}

#[tauri::command]
fn get_update_progress(state: State<'_, AppState>) -> UpdateProgress {
    state
        .update_progress
        .lock()
        .map(|p| p.clone())
        .unwrap_or_default()
}

#[tauri::command]
fn install_update(state: State<'_, AppState>) -> Result<(), String> {
    // 立即返回给前端，不再 800ms 无条件退出 UI：
    // 若 NSIS 在杀进程前失败，旧 UI 仍可用；若进入覆盖安装，NSIS 会终止本安装目录进程并在装完后凭 marker 拉起 UI。
    updater::install_update_impl(state.inner())
}

fn main() {
    let root = resolve_root().unwrap_or_else(|e| {
        eprintln!("room-watch: {e}");
        PathBuf::from(".")
    });
    match rw_app::ensure_default_config(&root) {
        Ok(true) => eprintln!("room-watch: 已生成默认配置 {}/config.yaml", root.display()),
        Ok(false) => {}
        Err(e) => eprintln!("room-watch: {e}"),
    }
    let state = AppState::new(root.clone());
    if let Err(e) = rw_app::rebase_model_paths_in_config_file(&state.config_path, &state.tool_dir) {
        eprintln!("room-watch: 模型路径重定位跳过（不影响启动）：{e}");
    }
    eprintln!(
        "room-watch v{} root={} config={}",
        state.version,
        state.root.display(),
        state.config_path.display()
    );
    // 单实例（resolve_root 之后、tauri builder 之前；selftest 跳过）
    if !selftest_active() {
        acquire_single_instance(&root);
    }

    tauri::Builder::default()
        .manage(state)
        .setup(|app| {
            let st = app.state::<AppState>();
            let scope = app.asset_protocol_scope();
            // WebView asset 协议只开放 captures 媒体目录：不再整目录开放 data/identity（含 templates.json）
            let identity_norm = normalize_lexical(&st.paths.identity_dir());
            for dir in st.allowed_media_dirs() {
                if identity_norm.is_some() && normalize_lexical(&dir) == identity_norm {
                    continue;
                }
                if let Err(e) = scope.allow_directory(&dir, true) {
                    eprintln!("asset scope allow {}: {e}", dir.display());
                }
            }
            // var/state 不整目录递归放行：只精确 allow_file 已知预览图（probe_camera.jpg / enroll_shot.jpg）
            let preview_dir = st.preview_state_dir();
            let _ = fs::create_dir_all(&preview_dir);
            for f in [rw_app::probe_camera_out_path(&st.root), rw_app::enroll_shot_out_path(&st.root)] {
                if rw_app::is_allowed_preview_state_media(&f, &preview_dir) {
                    if let Err(e) = scope.allow_file(&f) {
                        eprintln!("asset scope allow_file {}: {e}", f.display());
                    }
                }
            }
            // 纵深防御：敏感非媒体文件显式 forbid（Tauri forbid 优先级高于 allow）
            for sensitive in [
                st.paths.identity_dir().join("templates.json"),
                st.root.join("var").join("state").join("status.json"),
                st.root.join("var").join("state").join("desired_state.json"),
                st.root.join("var").join("state").join("update_relaunch"),
            ] {
                if rw_app::is_sensitive_non_media_state_file(&sensitive) {
                    let _ = scope.forbid_file(&sensitive);
                }
            }
            // F7-B2：首次运行默认开启自启 + 看门狗（selftest 跳过；失败只记日志）
            ensure_default_autostart(st.inner());
            if let Err(e) = setup_tray(app.handle()) {
                eprintln!("room-watch: 创建系统托盘失败：{e}");
            }
            if !selftest_active() {
                let tray_only = tray_autostart_mode(&std::env::args().collect::<Vec<_>>());
                if tray_only {
                    if let Some(win) = app.get_webview_window("main") {
                        if let Err(e) = win.hide() {
                            eprintln!("room-watch: --tray 隐藏主窗口失败：{e}");
                        }
                    }
                }
                // UI 打开时按 desired 幂等确保监控在跑（后台线程，不阻塞界面）
                let st_bg = st.inner().clone();
                let handle_bg = std::thread::spawn(move || {
                    let r = start_monitor_if_desired_impl(&st_bg);
                    if !r.ok {
                        eprintln!("room-watch: 按 desired 检查监控失败（忽略）：{:?}", r.error);
                    }
                });
                if let Ok(mut slot) = START_MONITOR_THREAD.lock() {
                    *slot = Some(handle_bg);
                }
                spawn_show_event_listener(app.handle(), &st.root);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" && !ALLOW_EXIT.load(Ordering::SeqCst) && !selftest_active() {
                    api.prevent_close();
                    if let Err(e) = window.hide() {
                        eprintln!("room-watch: 隐藏主窗口到托盘失败：{e}");
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            ui_ready,
            get_status,
            list_events,
            list_event_ids,
            preview_delete_events,
            delete_events,
            get_storage_stats,
            run_auto_cleanup_now,
            list_captures,
            get_event_by_id,
            get_vision_summary,
            app_info,
            open_video,
            list_people,
            mark_person,
            get_person_detail,
            get_owner_detail,
            set_person_avatar,
            rename_person,
            merge_person,
            get_person_voice_rule,
            save_person_voice_rule,
            preview_voice,
            get_settings,
            save_settings,
            test_notify,
            start_monitor,
            stop_monitor,
            autostart_status,
            set_autostart,
            list_cameras,
            probe_camera,
            enroll_owner,
            check_update,
            download_update,
            get_update_progress,
            install_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running room-watch");
}

#[cfg(test)]
mod tests {
    #[test]
    fn join_start_monitor_thread_drains_stored_handle_idempotently() {
        let h = std::thread::spawn(|| std::thread::sleep(std::time::Duration::from_millis(20)));
        *super::START_MONITOR_THREAD.lock().unwrap() = Some(h);
        super::join_start_monitor_thread();
        assert!(super::START_MONITOR_THREAD.lock().unwrap().is_none());
        super::join_start_monitor_thread();
    }
}


#[cfg(test)]
mod t7_open_video_tests {
    #[test]
    fn validate_open_video_path_canonicalize_and_ext_rules() {
        let base = std::env::temp_dir().join(format!("rw-t7-openvid-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()));
        let cap = base.join("captures");
        let out = base.join("outside");
        std::fs::create_dir_all(cap.join("sub")).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(cap.join("good.mp4"), b"v").unwrap();
        std::fs::write(cap.join("notes.txt"), b"t").unwrap();
        std::fs::write(out.join("secret.mp4"), b"v").unwrap();
        std::fs::create_dir_all(cap.join("dir.mp4")).unwrap();
        let allowed = vec![cap.clone()];

        let ok = super::validate_open_video_path(&cap.join("good.mp4").to_string_lossy(), &allowed).unwrap();
        assert!(ok.ends_with("good.mp4"));
        assert!(super::validate_open_video_path(&format!("{}/sub/../../outside/secret.mp4", cap.display()), &allowed).is_err());
        assert!(super::validate_open_video_path(&out.join("secret.mp4").to_string_lossy(), &allowed).is_err());
        assert!(super::validate_open_video_path(&cap.join("notes.txt").to_string_lossy(), &allowed).is_err());
        assert!(super::validate_open_video_path(&cap.join("missing.mp4").to_string_lossy(), &allowed).is_err());
        assert!(super::validate_open_video_path(&cap.join("dir.mp4").to_string_lossy(), &allowed).is_err());
        assert!(super::validate_open_video_path("", &allowed).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
