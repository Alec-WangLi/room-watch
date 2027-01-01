//! 开机自启：HKCU `Software\Microsoft\Windows\CurrentVersion\Run` 增/删/查。
//!
//! - 用户级（HKCU）不需要管理员权限；
//! - 默认值名 `room-watch`，默认 Run 命令指向同目录 `rw-app.exe --tray`（缺失时回退带 `--if-desired` 的看门狗启动命令）；
//! - Run 与计划任务看门狗命令解耦：`enable_all_split` 可分别指定，原 `enable_all` 用同一命令；
//! - 直接用 advapi32 注册表 API（不引入 `winreg`/`windows` 新依赖，离线可编译）；
//! - 测试用 `--key HKCU\Software\room-watch-autostart-test` 时同时隔离注册表键与计划任务名：
//!   非默认 Run 子键会派生 `room-watch-watchdog-test-<fnv1a32>` 独立任务名，绝不触碰生产任务；
//!   加 `--registry-only` 则完全不读、不写、不删除任何计划任务。真实 `--status`（不带 --registry-only）只读。
//! - 只支持 HKCU；传 HKLM/HKCR/HKU 等一律拒绝（本工具不需要管理员）。
use std::path::{Path, PathBuf};

use crate::watchdog::{self, Runner};

pub const DEFAULT_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
pub const DEFAULT_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const DEFAULT_VALUE_NAME: &str = "room-watch";

/// 计划任务看门狗任务名（HKCU 级，与 Run 值一起由 enable/disable 管理）。
pub fn watchdog_task_name() -> &'static str {
    crate::watchdog::WATCHDOG_TASK_NAME
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatus {
    pub key: String,
    pub value_name: String,
    pub enabled: bool,
    pub command: Option<String>,
    /// HKCU 计划任务 `room-watch-watchdog` 是否存在
    pub watchdog_enabled: bool,
    pub watchdog_task: String,
    pub watchdog_error: Option<String>,
}

/// `--disable` 的结果：Run 值是否真被删除 + 看门狗任务是否真被删除。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisableReport {
    pub run_removed: bool,
    pub watchdog_removed: bool,
    pub watchdog_error: Option<String>,
}

fn fnv1a32(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.as_bytes() {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// 正式 HKCU Run 子键用生产任务名；其它（测试）子键派生确定性隔离任务名。
pub fn watchdog_task_name_for_subkey(subkey: &str) -> String {
    let s = subkey.trim();
    if s.eq_ignore_ascii_case(DEFAULT_SUBKEY) {
        watchdog::WATCHDOG_TASK_NAME.to_string()
    } else {
        format!("room-watch-watchdog-test-{:08x}", fnv1a32(&s.to_ascii_lowercase()))
    }
}

/// enable：写 HKCU Run（失败即 Err）+ 注册看门狗计划任务（失败降级，不影响整体 ok）。
/// Run 与看门狗使用同一 `command`（兼容旧调用方，默认生产任务名）。
pub fn enable_all(subkey: &str, value_name: &str, command: &str) -> Result<AutostartStatus, String> {
    enable_all_split(subkey, value_name, command, command)
}

pub fn enable_all_split(
    subkey: &str,
    value_name: &str,
    run_command: &str,
    watchdog_command: &str,
) -> Result<AutostartStatus, String> {
    enable_all_split_named(subkey, value_name, run_command, watchdog_command, watchdog::WATCHDOG_TASK_NAME)
}

pub fn enable_all_split_named(
    subkey: &str,
    value_name: &str,
    run_command: &str,
    watchdog_command: &str,
    task_name: &str,
) -> Result<AutostartStatus, String> {
    enable_all_split_named_with(subkey, value_name, run_command, watchdog_command, task_name, &watchdog::real_runner)
}

pub fn enable_all_split_named_with(
    subkey: &str,
    value_name: &str,
    run_command: &str,
    watchdog_command: &str,
    task_name: &str,
    runner: Runner<'_>,
) -> Result<AutostartStatus, String> {
    enable(subkey, value_name, run_command)?;
    let (watchdog_enabled, watchdog_error) =
        match watchdog::install_task_with(task_name, watchdog_command, &watchdog::current_user_id(), runner) {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e)),
        };
    Ok(AutostartStatus {
        key: format!("HKCU\\{subkey}"),
        value_name: value_name.to_string(),
        enabled: true,
        command: Some(run_command.to_string()),
        watchdog_enabled,
        watchdog_task: task_name.to_string(),
        watchdog_error,
    })
}

/// disable：删 Run（忽略不存在）+ 删除指定看门狗任务（不存在幂等成功，删除失败记 `watchdog_error`）。
pub fn disable_all(subkey: &str, value_name: &str) -> Result<DisableReport, String> {
    disable_all_named(subkey, value_name, watchdog::WATCHDOG_TASK_NAME)
}

pub fn disable_all_named(subkey: &str, value_name: &str, task_name: &str) -> Result<DisableReport, String> {
    disable_all_named_with(subkey, value_name, task_name, &watchdog::real_runner)
}

pub fn disable_all_named_with(
    subkey: &str,
    value_name: &str,
    task_name: &str,
    runner: Runner<'_>,
) -> Result<DisableReport, String> {
    let run_removed = disable(subkey, value_name)?;
    let (watchdog_removed, watchdog_error) = match watchdog::delete_task_with(task_name, runner) {
        Ok(b) => (b, None),
        Err(e) => (false, Some(e)),
    };
    Ok(DisableReport { run_removed, watchdog_removed, watchdog_error })
}

fn watchdog_state_with(task_name: &str, runner: Runner<'_>) -> (bool, Option<String>) {
    let argv: Vec<String> = vec!["/Query".into(), "/TN".into(), task_name.to_string()];
    match runner(&argv) {
        Ok(o) => (o.code == 0, None),
        Err(e) => (false, Some(e)),
    }
}

/// 解析 `HKCU\Software\...` / `HKEY_CURRENT_USER\Software\...`，返回子键路径。
pub fn parse_reg_key(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    let lower = s.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("hkcu\\") {
        &s[s.len() - r.len()..]
    } else if let Some(r) = lower.strip_prefix("hkey_current_user\\") {
        &s[s.len() - r.len()..]
    } else if lower.starts_with("hklm") || lower.starts_with("hkey_local_machine") || lower.starts_with("hkcr") || lower.starts_with("hku") {
        return Err(format!("仅支持 HKCU（用户级）注册表键，拒绝: {raw}"));
    } else if lower.starts_with("hkcu") || lower.starts_with("hkey_current_user") {
        return Err(format!("注册表键缺少子路径: {raw}"));
    } else {
        s
    };
    let sub = rest.trim_matches('\\');
    if sub.is_empty() {
        return Err(format!("注册表子键为空: {raw}"));
    }
    Ok(sub.to_string())
}

fn win_clean_path(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").replace('"', "")
}

/// 看门狗计划任务拉起命令：`"<agent>" start --if-desired --root "<root>" --config "<root>\config.yaml"`。
/// 带 `--if-desired`，用户手动停止监控后看门狗不会违背意愿拉起。
pub fn build_watchdog_start_command(agent_exe: &Path, root: &Path) -> String {
    format!(
        "\"{}\" start --if-desired --root \"{}\" --config \"{}\"",
        win_clean_path(agent_exe),
        win_clean_path(root),
        win_clean_path(&root.join("config.yaml"))
    )
}

/// Run 托盘自启命令：`"<ui>" --tray --root "<root>"`（不附加 --config，rw-app 只解析 --root）。
pub fn build_tray_run_command(ui_exe: &Path, root: &Path) -> String {
    format!("\"{}\" --tray --root \"{}\"", win_clean_path(ui_exe), win_clean_path(root))
}

/// 默认 Run 自启命令：ui_exe 存在时返回 `rw-app.exe --tray --root ...`；
/// 不存在时退化为同目录 `rw-agent-cli.exe start --if-desired ...`，绝不指向不存在的 ui_exe 或 `rw-aux-cli.exe start`。
pub fn build_run_command(ui_exe: &Path, root: &Path) -> String {
    if ui_exe.is_file() {
        build_tray_run_command(ui_exe, root)
    } else {
        let dir = ui_exe.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        build_watchdog_start_command(&dir.join("rw-agent-cli.exe"), root)
    }
}

fn sibling_tool(name: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join(name)))
        .unwrap_or_else(|| PathBuf::from(name))
}

/// 默认看门狗命令：找不到同目录 `rw-agent-cli.exe` 时返回 Err，绝不退化到 `rw-aux-cli.exe start`。
pub fn default_watchdog_command(root: &Path) -> Result<String, String> {
    let agent = sibling_tool("rw-agent-cli.exe");
    if !agent.is_file() {
        return Err(format!("找不到 rw-agent-cli.exe，无法生成默认看门狗命令（预期位置: {}）", agent.display()));
    }
    Ok(build_watchdog_start_command(&agent, root))
}

/// 默认 Run 命令：优先同目录 `rw-app.exe --tray --root ...`；rw-app 缺失时回退 `default_watchdog_command`。
pub fn default_run_command(root: &Path) -> Result<String, String> {
    let ui = sibling_tool("rw-app.exe");
    if ui.is_file() {
        return Ok(build_run_command(&ui, root));
    }
    default_watchdog_command(root)
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const KEY_WOW64_64KEY: u32 = 0x0100;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegCreateKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *mut u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *mut SecurityAttributes,
            phk_result: *mut isize,
            lpdw_disposition: *mut u32,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteValueW(hkey: isize, lp_value_name: *const u16) -> i32;
        fn RegDeleteKeyW(hkey: isize, lp_sub_key: *const u16) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open(subkey: &str, sam: u32) -> Result<isize, (i32, String)> {
        let w = wide(subkey);
        let mut h: isize = 0;
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, w.as_ptr(), 0, sam | KEY_WOW64_64KEY, &mut h) };
        if rc == ERROR_SUCCESS {
            Ok(h)
        } else {
            Err((rc, format!("RegOpenKeyExW 失败 rc={rc}")))
        }
    }

    pub fn query(subkey: &str, value_name: &str) -> Result<Option<String>, String> {
        let h = match open(subkey, KEY_QUERY_VALUE) {
            Ok(h) => h,
            Err((ERROR_FILE_NOT_FOUND, _)) => return Ok(None),
            Err((_, e)) => return Err(e),
        };
        let name = wide(value_name);
        let mut ty: u32 = 0;
        let mut size: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(h, name.as_ptr(), null_mut(), &mut ty, null_mut(), &mut size)
        };
        if rc == ERROR_FILE_NOT_FOUND {
            unsafe { RegCloseKey(h) };
            return Ok(None);
        }
        if rc != ERROR_SUCCESS || size == 0 {
            unsafe { RegCloseKey(h) };
            return Err(format!("RegQueryValueExW 查询失败 rc={rc}"));
        }
        let mut buf = vec![0u16; (size as usize + 1) / 2];
        let mut size2 = size;
        let rc2 = unsafe {
            RegQueryValueExW(
                h,
                name.as_ptr(),
                null_mut(),
                &mut ty,
                buf.as_mut_ptr() as *mut u8,
                &mut size2,
            )
        };
        unsafe { RegCloseKey(h) };
        if rc2 != ERROR_SUCCESS {
            return Err(format!("RegQueryValueExW 读取失败 rc={rc2}"));
        }
        let units = (size2 as usize) / 2;
        let slice = &buf[..units.min(buf.len())];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Ok(Some(String::from_utf16_lossy(&slice[..end])))
    }

    pub fn set(subkey: &str, value_name: &str, command: &str) -> Result<(), String> {
        let wsub = wide(subkey);
        let mut h: isize = 0;
        let mut disposition: u32 = 0;
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wsub.as_ptr(),
                0,
                null_mut(),
                0,
                KEY_SET_VALUE | KEY_WOW64_64KEY,
                null_mut(),
                &mut h,
                &mut disposition,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(format!("RegCreateKeyExW 失败 rc={rc}"));
        }
        let name = wide(value_name);
        let data = wide(command);
        let bytes = data.len() * 2;
        let rc2 = unsafe {
            RegSetValueExW(
                h,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                bytes as u32,
            )
        };
        unsafe { RegCloseKey(h) };
        if rc2 == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!("RegSetValueExW 失败 rc={rc2}"))
        }
    }

    pub fn delete(subkey: &str, value_name: &str) -> Result<bool, String> {
        let h = match open(subkey, KEY_SET_VALUE) {
            Ok(h) => h,
            Err((ERROR_FILE_NOT_FOUND, _)) => return Ok(false),
            Err((_, e)) => return Err(e),
        };
        let name = wide(value_name);
        let rc = unsafe { RegDeleteValueW(h, name.as_ptr()) };
        unsafe { RegCloseKey(h) };
        match rc {
            ERROR_SUCCESS => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            _ => Err(format!("RegDeleteValueW 失败 rc={rc}")),
        }
    }

    pub fn delete_key(subkey: &str) -> Result<bool, String> {
        let w = wide(subkey);
        let rc = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, w.as_ptr()) };
        match rc {
            ERROR_SUCCESS => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            _ => Err(format!("RegDeleteKeyW 失败 rc={rc}")),
        }
    }

    #[allow(dead_code)]
    fn _keep(_: *const c_void) {
        let _ = null::<c_void>();
    }
}

#[cfg(not(windows))]
mod stub {
    pub fn query(_subkey: &str, _value_name: &str) -> Result<Option<String>, String> {
        Err("注册表自启仅支持 Windows".into())
    }
    pub fn set(_subkey: &str, _value_name: &str, _command: &str) -> Result<(), String> {
        Err("注册表自启仅支持 Windows".into())
    }
    pub fn delete(_subkey: &str, _value_name: &str) -> Result<bool, String> {
        Err("注册表自启仅支持 Windows".into())
    }
    pub fn delete_key(_subkey: &str) -> Result<bool, String> {
        Err("注册表自启仅支持 Windows".into())
    }
}

#[cfg(windows)]
use win::{delete as delete_value, set};
#[cfg(not(windows))]
use stub::{delete as delete_value, set};

/// 删除整个子键（仅测试清理用；键非空时 Windows 会拒绝删除）。
pub fn delete_key(subkey: &str) -> Result<bool, String> {
    #[cfg(windows)]
    {
        win::delete_key(subkey)
    }
    #[cfg(not(windows))]
    {
        stub::delete_key(subkey)
    }
}

pub fn query(subkey: &str, value_name: &str) -> Result<Option<String>, String> {
    #[cfg(windows)]
    {
        win::query(subkey, value_name)
    }
    #[cfg(not(windows))]
    {
        stub::query(subkey, value_name)
    }
}

pub fn enable(subkey: &str, value_name: &str, command: &str) -> Result<(), String> {
    if command.trim().is_empty() {
        return Err("自启命令为空".into());
    }
    set(subkey, value_name, command)
}

/// 返回是否真的删除了一个存在的值（本来就没有 → Ok(false)）。
pub fn disable(subkey: &str, value_name: &str) -> Result<bool, String> {
    delete_value(subkey, value_name)
}

pub fn status(subkey: &str, value_name: &str) -> Result<AutostartStatus, String> {
    status_with(subkey, value_name, &watchdog::real_runner)
}

pub fn status_with(subkey: &str, value_name: &str, runner: Runner<'_>) -> Result<AutostartStatus, String> {
    status_named_with(subkey, value_name, watchdog::WATCHDOG_TASK_NAME, runner)
}

pub fn status_named(subkey: &str, value_name: &str, task_name: &str) -> Result<AutostartStatus, String> {
    status_named_with(subkey, value_name, task_name, &watchdog::real_runner)
}

pub fn status_named_with(
    subkey: &str,
    value_name: &str,
    task_name: &str,
    runner: Runner<'_>,
) -> Result<AutostartStatus, String> {
    let command = query(subkey, value_name)?;
    let (watchdog_enabled, watchdog_error) = watchdog_state_with(task_name, runner);
    Ok(AutostartStatus {
        key: format!("HKCU\\{subkey}"),
        value_name: value_name.to_string(),
        enabled: command.as_ref().map(|c| !c.is_empty()).unwrap_or(false),
        command,
        watchdog_enabled,
        watchdog_task: task_name.to_string(),
        watchdog_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reg_key_accepts_hkcu_forms_and_rejects_other_hives() {
        assert_eq!(parse_reg_key(DEFAULT_KEY).unwrap(), DEFAULT_SUBKEY);
        assert_eq!(
            parse_reg_key(r"HKEY_CURRENT_USER\Software\room-watch-autostart-test").unwrap(),
            r"Software\room-watch-autostart-test"
        );
        assert_eq!(parse_reg_key(r"HKCU\Software\X\").unwrap(), r"Software\X");
        assert_eq!(parse_reg_key(r"Software\X").unwrap(), r"Software\X");
        assert!(parse_reg_key(r"HKLM\Software\X").is_err());
        assert!(parse_reg_key(r"HKEY_LOCAL_MACHINE\Software\X").is_err());
        assert!(parse_reg_key("HKCU\\").is_err());
        assert!(parse_reg_key("HKCU").is_err());
    }

    use crate::watchdog::{Runner, SchtasksOutput};
    use std::cell::RefCell;
    use std::path::Path;

    fn ok_runner<'a>(calls: &'a RefCell<Vec<Vec<String>>>) -> impl Fn(&[String]) -> Result<SchtasksOutput, String> + 'a {
        move |argv: &[String]| {
            calls.borrow_mut().push(argv.to_vec());
            Ok(SchtasksOutput { code: 0, stdout: String::new(), stderr: String::new() })
        }
    }

    #[test]
    fn watchdog_task_name_for_subkey_isolates_test_keys() {
        assert_eq!(watchdog_task_name_for_subkey(DEFAULT_SUBKEY), "room-watch-watchdog");
        assert_eq!(watchdog_task_name_for_subkey(&DEFAULT_SUBKEY.to_uppercase()), "room-watch-watchdog");
        let a = watchdog_task_name_for_subkey(r"Software\room-watch-autostart-test-a");
        let b = watchdog_task_name_for_subkey(r"Software\room-watch-autostart-test-b");
        assert_ne!(a, b);
        assert_eq!(a, watchdog_task_name_for_subkey(r"Software\room-watch-autostart-test-a"));
        for name in [&a, &b] {
            assert_ne!(name, "room-watch-watchdog");
            assert!(name.starts_with("room-watch-watchdog-test-"), "{name}");
        }
    }

    #[test]
    fn named_enable_disable_status_and_delete_failure_use_isolated_task_name() {
        let suffix = std::process::id();
        let sub_a = format!(r"Software\room-watch-autostart-test-t8a-{suffix}-a");
        let sub_b = format!(r"Software\room-watch-autostart-test-t8a-{suffix}-b");
        let task_a = watchdog_task_name_for_subkey(&sub_a);
        let task_b = watchdog_task_name_for_subkey(&sub_b);
        assert_ne!(task_a, task_b);

        let calls = RefCell::new(Vec::new());
        let r = ok_runner(&calls);
        let st_a = enable_all_split_named_with(&sub_a, "v", "\"C:\\app\\rw-app.exe\" --tray", "\"C:\\app\\rw-agent-cli.exe\" start --if-desired", &task_a, &r).unwrap();
        assert!(st_a.watchdog_enabled && st_a.watchdog_error.is_none());
        assert_eq!(st_a.watchdog_task, task_a);
        enable_all_split_named_with(&sub_b, "v", "run-cmd", "wd-cmd", &task_b, &r).unwrap();

        let st_q = status_named_with(&sub_a, "v", &task_a, &r).unwrap();
        assert!(st_q.enabled && st_q.watchdog_enabled);
        assert_eq!(st_q.watchdog_task, task_a);

        let rep = disable_all_named_with(&sub_a, "v", &task_a, &r).unwrap();
        assert!(rep.watchdog_removed && rep.watchdog_error.is_none());
        let rep_b = disable_all_named_with(&sub_b, "v", &task_b, &r).unwrap();
        assert!(rep_b.watchdog_removed);

        {
            let c = calls.borrow();
            assert!(!c.is_empty());
            for argv in c.iter() {
                let tn_pos = argv.iter().position(|x| x == "/TN").expect("argv 含 /TN");
                let tn = &argv[tn_pos + 1];
                assert_ne!(tn, "room-watch-watchdog", "测试 key 绝不触碰生产任务名: {argv:?}");
                assert!(tn == &task_a || tn == &task_b, "任务名必须是隔离派生名: {argv:?}");
            }
            let create_tns: Vec<&str> = c.iter().filter(|a| a[0] == "/Create").map(|a| a[2].as_str()).collect();
            assert_eq!(create_tns, vec![task_a.as_str(), task_b.as_str()]);
        }
        let _ = delete_key(&sub_a);
        let _ = delete_key(&sub_b);

        // disable 看门狗删除失败 → watchdog_error 非空，Run 已删
        let del_fail = |argv: &[String]| -> Result<SchtasksOutput, String> {
            if argv[0] == "/Query" {
                Ok(SchtasksOutput { code: 0, stdout: String::new(), stderr: String::new() })
            } else {
                Ok(SchtasksOutput { code: 9, stdout: String::new(), stderr: "ERROR: delete denied".into() })
            }
        };
        let sub_c = format!(r"Software\room-watch-autostart-test-t8a-{suffix}-c");
        let task_c = watchdog_task_name_for_subkey(&sub_c);
        enable(&sub_c, "v", "run-cmd").unwrap();
        let rep2 = disable_all_named_with(&sub_c, "v", &task_c, &del_fail).unwrap();
        assert!(rep2.watchdog_error.as_deref().unwrap_or("").contains("delete denied"), "{rep2:?}");
        assert!(!query(&sub_c, "v").unwrap().is_some(), "Run 值已删除");
        let _ = delete_key(&sub_c);
    }

    #[test]
    fn status_with_uses_injected_runner_for_watchdog_branch() {
        let sub = format!(r"Software\room-watch-autostart-test-t8a-status-{}", std::process::id());
        enable(&sub, "v", "cmd").unwrap();
        let calls = RefCell::new(Vec::new());
        let r: Runner<'_> = &ok_runner(&calls);
        let st = status_with(&sub, "v", r).unwrap();
        assert!(st.enabled && st.watchdog_enabled);
        assert_eq!(st.watchdog_task, "room-watch-watchdog");
        assert_eq!(calls.borrow().len(), 1, "watchdog_state 走注入 runner 一次");
        assert_eq!(calls.borrow()[0], vec!["/Query", "/TN", "room-watch-watchdog"]);
        disable(&sub, "v").unwrap();
        let _ = delete_key(&sub);
    }

    #[test]
    fn command_builders_quote_spaces_and_fallback_if_desired() {
        let agent = Path::new(r"C:\Program Files\room-watch\rw-agent-cli.exe");
        let root = Path::new(r"D:\Data Root\room-watch");
        let wd = build_watchdog_start_command(agent, root);
        assert_eq!(
            wd,
            r#""C:\Program Files\room-watch\rw-agent-cli.exe" start --if-desired --root "D:\Data Root\room-watch" --config "D:\Data Root\room-watch\config.yaml""#
        );

        let tmp = std::env::temp_dir().join(format!("rw-t8a-cmd-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let missing_ui = tmp.join("rw-app.exe");
        let fallback = build_run_command(&missing_ui, root);
        assert!(fallback.contains("rw-agent-cli.exe") && fallback.contains("start --if-desired"), "{fallback}");
        assert!(!fallback.contains("rw-aux-cli"), "{fallback}");
        let ui = tmp.join("rw-app.exe");
        std::fs::write(&ui, b"dummy").unwrap();
        let run = build_run_command(&ui, root);
        assert!(run.ends_with(r#"--tray --root "D:\Data Root\room-watch""#) && run.contains("rw-app.exe"), "{run}");
        assert!(!run.contains("--if-desired") && !run.contains("rw-aux-cli"), "{run}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn nsi_refresh_autostart_contract_and_bom() {
        let raw = include_bytes!("../../scripts/installer/room-watch.nsi");
        assert!(raw.starts_with(&[0xEF, 0xBB, 0xBF]), "NSI 必须保留 UTF-8 BOM");
        let text = std::str::from_utf8(&raw[3..]).unwrap();
        assert!(!text.replace("\r\n", "").contains('\n'), "NSI 必须纯 CRLF");
        assert!(text.contains("ReadRegStr") && text.contains(r#""room-watch""#), "NSI 先读 Run 值判断是否已启用");
        assert!(text.contains(r#"autostart --enable --app-dir "$INSTDIR" --root "$RW_DATA_ROOT""#), "NSI 刷新自启命令路径");
        let refresh_pos = text.find("autostart --enable --app-dir").unwrap();
        let resume_pos = text.find("start --if-desired --root").unwrap();
        assert!(refresh_pos < resume_pos, "刷新自启应在恢复监控块之前");
    }
}
