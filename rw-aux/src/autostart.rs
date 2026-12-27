//! 开机自启：HKCU `Software\Microsoft\Windows\CurrentVersion\Run` 增/删/查。
//!
//! - 用户级（HKCU）不需要管理员权限；
//! - 默认值名 `room-watch`，默认命令指向当前目录的 `rw-agent-cli.exe start`（找不到则当前 exe）；
//! - Run 与计划任务看门狗命令解耦：`enable_all_split` 可分别指定，原 `enable_all` 用同一命令；
//! - 直接用 advapi32 注册表 API（不引入 `winreg`/`windows` 新依赖，离线可编译）；
//! - 测试用 `--key HKCU\Software\room-watch-autostart-test`，**自动化验证不改真实 Run 键**；
//!   真实 `--status` 只读。
//! - 只支持 HKCU；传 HKLM/HKCR/HKU 等一律拒绝（本工具不需要管理员）。
use std::path::PathBuf;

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

/// enable：写 HKCU Run（失败即 Err）+ 注册看门狗计划任务（失败降级，不影响整体 ok）。
/// Run 与看门狗使用同一 `command`（兼容旧调用方）。
pub fn enable_all(subkey: &str, value_name: &str, command: &str) -> Result<AutostartStatus, String> {
    enable_all_split(subkey, value_name, command, command)
}

/// enable 解耦版：Run 写 `run_command`（通常是托盘 UI 命令），看门狗计划任务跑 `watchdog_command`
/// （通常是 agent `--if-desired` 拉起命令）；看门狗安装失败仍降级为 `watchdog_error`。
pub fn enable_all_split(
    subkey: &str,
    value_name: &str,
    run_command: &str,
    watchdog_command: &str,
) -> Result<AutostartStatus, String> {
    enable(subkey, value_name, run_command)?;
    let (watchdog_enabled, watchdog_error) = match crate::watchdog::install_task(watchdog_command) {
        Ok(()) => (true, None),
        Err(e) => (false, Some(e)),
    };
    Ok(AutostartStatus {
        key: format!("HKCU\\{subkey}"),
        value_name: value_name.to_string(),
        enabled: true,
        command: Some(run_command.to_string()),
        watchdog_enabled,
        watchdog_task: crate::watchdog::WATCHDOG_TASK_NAME.to_string(),
        watchdog_error,
    })
}

/// disable：删 Run（忽略不存在，现有语义）+ 删除看门狗任务（忽略不存在）。
pub fn disable_all(subkey: &str, value_name: &str) -> Result<DisableReport, String> {
    let run_removed = disable(subkey, value_name)?;
    let (watchdog_removed, watchdog_error) = match crate::watchdog::delete_task() {
        Ok(b) => (b, None),
        Err(e) => (false, Some(e)),
    };
    Ok(DisableReport { run_removed, watchdog_removed, watchdog_error })
}

fn watchdog_state() -> (bool, Option<String>) {
    let argv: Vec<String> = vec![
        "/Query".into(),
        "/TN".into(),
        crate::watchdog::WATCHDOG_TASK_NAME.to_string(),
    ];
    match crate::watchdog::real_runner(&argv) {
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

/// 默认自启命令：优先同目录 `rw-agent-cli.exe start`，否则当前 exe `start`。
pub fn default_command() -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rw-agent-cli.exe"));
    let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let agent = dir.join("rw-agent-cli.exe");
    let target = if agent.is_file() { agent } else { exe };
    format!("\"{}\" start", target.display())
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
    let command = query(subkey, value_name)?;
    let (watchdog_enabled, watchdog_error) = watchdog_state();
    Ok(AutostartStatus {
        key: format!("HKCU\\{subkey}"),
        value_name: value_name.to_string(),
        enabled: command.as_ref().map(|c| !c.is_empty()).unwrap_or(false),
        command,
        watchdog_enabled,
        watchdog_task: crate::watchdog::WATCHDOG_TASK_NAME.to_string(),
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

    #[test]
    fn default_command_points_to_agent_start_or_self() {
        let cmd = default_command();
        assert!(cmd.ends_with(" start"), "{cmd}");
        assert!(cmd.starts_with('"'), "{cmd}");
        assert!(cmd.to_ascii_lowercase().contains("rw-agent-cli.exe") || cmd.to_ascii_lowercase().contains("rw_aux"), "{cmd}");
    }
}
