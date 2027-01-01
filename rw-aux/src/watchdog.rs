//! 计划任务看门狗：注册/查询/删除 `room-watch-watchdog`（每 5 分钟幂等拉起 guardian）。
//!
//! - 任务名固定 `room-watch-watchdog`，HKCU 级（`InteractiveToken` + `LeastPrivilege`，不需管理员）；
//! - 通过 `schtasks.exe /Create /TN <task> /XML <file> /F` 注册，XML 为 UTF-16LE + BOM 的临时文件；
//! - 触发器 `<LogonTrigger>`（登录即跑一次）+ `<TimeTrigger>`（固定过去 StartBoundary，注册后立即生效，每 `PT5M` 无限重复、不写 Duration）；动作由调用方传入的 `--command`
//!   字符串按“引号/首个空格”拆成 exe + args（rw-aux 只负责原样拆分）；
//! - 失败不 panic：注册失败由调用方降级（Run 仍 ok，仅 `watchdog_enabled=false`）。
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const WATCHDOG_TASK_NAME: &str = "room-watch-watchdog";
pub const WATCHDOG_INTERVAL: &str = "PT5M";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSplit {
    pub exe: String,
    pub args: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SchtasksOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// 把命令字符串拆成 exe + args：以 `"` 开头取到下一个 `"` 为 exe，其余为 args；
/// 否则按第一个空格拆。
pub fn split_command(command: &str) -> Result<CommandSplit, String> {
    let s = command.trim();
    if s.is_empty() {
        return Err("自启命令为空".into());
    }
    if let Some(rest) = s.strip_prefix('"') {
        match rest.find('"') {
            Some(end) => Ok(CommandSplit {
                exe: rest[..end].to_string(),
                args: rest[end + 1..].trim().to_string(),
            }),
            None => Ok(CommandSplit { exe: rest.trim_end_matches('"').to_string(), args: String::new() }),
        }
    } else {
        match s.find(' ') {
            Some(i) => Ok(CommandSplit { exe: s[..i].to_string(), args: s[i + 1..].trim().to_string() }),
            None => Ok(CommandSplit { exe: s.to_string(), args: String::new() }),
        }
    }
}

/// `USERDOMAIN\USERNAME`；缺 domain 退化为 `USERNAME`；都缺退化为 `%USERNAME%`。
pub fn build_user_id(domain: Option<&str>, name: Option<&str>) -> String {
    let d = domain.map(str::trim).filter(|s| !s.is_empty());
    let n = name.map(str::trim).filter(|s| !s.is_empty());
    match (d, n) {
        (Some(d), Some(n)) => format!("{d}\\{n}"),
        (None, Some(n)) => n.to_string(),
        (Some(d), None) => format!("{d}\\%USERNAME%"),
        (None, None) => "%USERNAME%".to_string(),
    }
}

pub fn current_user_id() -> String {
    let domain = std::env::var("USERDOMAIN").ok();
    let name = std::env::var("USERNAME").ok();
    build_user_id(domain.as_deref(), name.as_deref())
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// UTF-16LE 带 BOM（Task Scheduler 对 XML 导入的编码要求）。
pub fn encode_utf16le_with_bom(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + s.len() * 2);
    out.extend_from_slice(&[0xFF, 0xFE]);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

pub fn temp_xml_path() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("room-watch-watchdog-{}-{seq}.xml", std::process::id()))
}

/// 生成任务 XML（`<Interval>PT5M</Interval>` 不写 Duration = 无限重复）。
pub fn task_xml(task_name: &str, user: &str, command: &str) -> Result<String, String> {
    let c = split_command(command)?;
    let user_x = xml_escape(user);
    let exe_x = xml_escape(&c.exe);
    let args_x = xml_escape(&c.args);
    let name_x = xml_escape(task_name);
    let work_dir_tag = Path::new(&c.exe)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|d| format!("      <WorkingDirectory>{}</WorkingDirectory>\n", xml_escape(&d.to_string_lossy())))
        .unwrap_or_default();
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
  <RegistrationInfo>\n\
    <Description>room-watch watchdog: 每 5 分钟幂等拉起 guardian（仅 desired=true 时启动）</Description>\n\
    <URI>\\{name_x}</URI>\n\
  </RegistrationInfo>\n\
  <Triggers>\n\
    <LogonTrigger>\n\
      <Enabled>true</Enabled>\n\
      <UserId>{user_x}</UserId>\n\
    </LogonTrigger>\n\
    <TimeTrigger>\n\
      <Enabled>true</Enabled>\n\
      <StartBoundary>2026-01-01T00:00:00</StartBoundary>\n\
      <Repetition>\n\
        <Interval>{WATCHDOG_INTERVAL}</Interval>\n\
        <StopAtDurationEnd>false</StopAtDurationEnd>\n\
      </Repetition>\n\
    </TimeTrigger>\n\
  </Triggers>\n\
  <Principals>\n\
    <Principal id=\"Author\">\n\
      <UserId>{user_x}</UserId>\n\
      <LogonType>InteractiveToken</LogonType>\n\
      <RunLevel>LeastPrivilege</RunLevel>\n\
    </Principal>\n\
  </Principals>\n\
  <Settings>\n\
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n\
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n\
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n\
    <AllowHardTerminate>true</AllowHardTerminate>\n\
    <StartWhenAvailable>true</StartWhenAvailable>\n\
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\n\
    <IdleSettings>\n\
      <StopOnIdleEnd>false</StopOnIdleEnd>\n\
      <RestartOnIdle>false</RestartOnIdle>\n\
    </IdleSettings>\n\
    <AllowStartOnDemand>true</AllowStartOnDemand>\n\
    <Enabled>true</Enabled>\n\
    <Hidden>false</Hidden>\n\
    <RunOnlyIfIdle>false</RunOnlyIfIdle>\n\
    <WakeToRun>false</WakeToRun>\n\
    <ExecutionTimeLimit>PT1M</ExecutionTimeLimit>\n\
    <Priority>7</Priority>\n\
  </Settings>\n\
  <Actions Context=\"Author\">\n\
    <Exec>\n\
      <Command>{exe_x}</Command>\n\
      <Arguments>{args_x}</Arguments>\n\
{work_dir_tag}\
    </Exec>\n\
  </Actions>\n\
</Task>\n"
    ))
}

/// 真实 runner：`schtasks.exe <argv>`，`CREATE_NO_WINDOW` 隐藏窗口，返回退出码与输出。
pub fn real_runner(argv: &[String]) -> Result<SchtasksOutput, String> {
    let mut cmd = std::process::Command::new("schtasks.exe");
    cmd.args(argv).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().map_err(|e| format!("调用 schtasks.exe 失败: {e}"))?;
    Ok(SchtasksOutput {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

pub type Runner<'a> = &'a dyn Fn(&[String]) -> Result<SchtasksOutput, String>;

fn command_summary(out: &SchtasksOutput) -> String {
    let raw = if out.stderr.trim().is_empty() { &out.stdout } else { &out.stderr };
    let clean = rw_core::redact::redact_text_urls(raw).replace(['\r', '\n'], " ").trim().to_string();
    clean.chars().take(200).collect()
}

/// Query 非 0 时，仅当输出明确表示“找不到任务”才视为不存在；权限/系统错误不当作不存在。
fn query_indicates_missing(out: &SchtasksOutput) -> bool {
    if out.code == 0 {
        return false;
    }
    let text = format!("{} {}", out.stderr, out.stdout).to_ascii_lowercase();
    ["cannot find", "does not exist", "not exist", "找不到", "不存在"].iter().any(|k| text.contains(k))
}

pub fn install_task_with(task: &str, command: &str, user: &str, runner: Runner<'_>) -> Result<(), String> {
    let xml = task_xml(task, user, command)?;
    let path = temp_xml_path();
    fs::write(&path, encode_utf16le_with_bom(&xml))
        .map_err(|e| format!("写临时 XML {} 失败: {e}", path.display()))?;
    let argv: Vec<String> = vec![
        "/Create".into(),
        "/TN".into(),
        task.into(),
        "/XML".into(),
        path.to_string_lossy().to_string(),
        "/F".into(),
    ];
    let res = runner(&argv);
    let _ = fs::remove_file(&path);
    let out = res?;
    if out.code == 0 {
        Ok(())
    } else {
        Err(format!("schtasks /Create 退出码 {}: {}", out.code, command_summary(&out)))
    }
}

pub fn task_exists_with(task: &str, runner: Runner<'_>) -> bool {
    let argv: Vec<String> = vec!["/Query".into(), "/TN".into(), task.into()];
    matches!(runner(&argv), Ok(o) if o.code == 0)
}

/// 删除计划任务：先 /Query 判断是否存在；确认不存在 → 幂等 Ok(false)；
/// 存在或查询结果无法明确判为不存在 → 尝试 /Delete，非 0 退出返回 Err（调用方映射 watchdog_error）。
pub fn delete_task_with(task: &str, runner: Runner<'_>) -> Result<bool, String> {
    let qargv: Vec<String> = vec!["/Query".into(), "/TN".into(), task.into()];
    if let Ok(q) = runner(&qargv) {
        if query_indicates_missing(&q) {
            return Ok(false);
        }
    }
    let dargv: Vec<String> = vec!["/Delete".into(), "/TN".into(), task.into(), "/F".into()];
    let out = runner(&dargv)?;
    if out.code == 0 {
        Ok(true)
    } else {
        Err(format!("schtasks /Delete 退出码 {}: {}", out.code, command_summary(&out)))
    }
}

pub fn install_task(command: &str) -> Result<(), String> {
    install_task_with(WATCHDOG_TASK_NAME, command, &current_user_id(), &real_runner)
}

pub fn task_exists() -> bool {
    task_exists_with(WATCHDOG_TASK_NAME, &real_runner)
}

pub fn delete_task() -> Result<bool, String> {
    delete_task_with(WATCHDOG_TASK_NAME, &real_runner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Mutex;

    /// `temp_xml_path()` 固定为 `%TEMP%\room-watch-watchdog-<pid>.xml`（按 brief），
    /// 同进程并行测试会互删同一个文件，这里在测试侧串行化。
    static XML_LOCK: Mutex<()> = Mutex::new(());

    fn fake_runner<'a>(
        code: i32,
        stderr: &'a str,
        calls: &'a RefCell<Vec<Vec<String>>>,
    ) -> impl Fn(&[String]) -> Result<SchtasksOutput, String> + 'a {
        move |argv: &[String]| {
            calls.borrow_mut().push(argv.to_vec());
            Ok(SchtasksOutput { code, stdout: String::new(), stderr: stderr.to_string() })
        }
    }

    #[test]
    fn split_command_handles_quotes_plain_and_paths_with_spaces() {
        let a = split_command(
            "\"C:\\Program Files\\room-watch\\rw-agent-cli.exe\" start --if-desired --root C:\\wd --config C:\\wd\\config.yaml",
        )
        .unwrap();
        assert_eq!(a.exe, r"C:\Program Files\room-watch\rw-agent-cli.exe");
        assert_eq!(a.args, r"start --if-desired --root C:\wd --config C:\wd\config.yaml");

        let b = split_command("C:\\rw\\rw-agent-cli.exe start --if-desired").unwrap();
        assert_eq!(b.exe, r"C:\rw\rw-agent-cli.exe");
        assert_eq!(b.args, "start --if-desired");

        let c = split_command("C:\\rw\\rw-agent-cli.exe").unwrap();
        assert_eq!(c.exe, r"C:\rw\rw-agent-cli.exe");
        assert_eq!(c.args, "");

        assert!(split_command("   ").is_err());
    }

    #[test]
    fn user_id_falls_back_from_domain_username() {
        assert_eq!(build_user_id(Some("PC"), Some("alice")), r"PC\alice");
        assert_eq!(build_user_id(None, Some("alice")), "alice");
        assert_eq!(build_user_id(Some(""), Some("alice")), "alice");
        assert_eq!(build_user_id(Some("PC"), None), r"PC\%USERNAME%");
        assert_eq!(build_user_id(None, None), "%USERNAME%");
    }

    #[test]
    fn task_xml_contains_trigger_repetition_principal_settings_and_action() {
        let xml = task_xml(
            WATCHDOG_TASK_NAME,
            r"PC\alice",
            "\"C:\\Program Files\\rw\\rw-agent-cli.exe\" start --if-desired --root C:\\wd",
        )
        .unwrap();
        for needle in [
            "<LogonTrigger>",
            "<TimeTrigger>",
            "<StartBoundary>2026-01-01T00:00:00</StartBoundary>",
            r"<UserId>PC\alice</UserId>",
            "<Repetition>",
            "<Interval>PT5M</Interval>",
            "<StopAtDurationEnd>false</StopAtDurationEnd>",
            "<LogonType>InteractiveToken</LogonType>",
            "<RunLevel>LeastPrivilege</RunLevel>",
            "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<RunOnlyIfIdle>false</RunOnlyIfIdle>",
            "<ExecutionTimeLimit>PT1M</ExecutionTimeLimit>",
            "<Enabled>true</Enabled>",
            r"<Command>C:\Program Files\rw\rw-agent-cli.exe</Command>",
            r"<Arguments>start --if-desired --root C:\wd</Arguments>",
            "room-watch-watchdog",
        ] {
            assert!(xml.contains(needle), "XML 缺少 {needle}\n{xml}");
        }
        assert!(!xml.contains("<Duration>"), "不写 Duration = 无限重复\n{xml}");
        let lt_start = xml.find("<LogonTrigger>").unwrap();
        let lt_end = xml.find("</LogonTrigger>").unwrap() + "</LogonTrigger>".len();
        let lt = &xml[lt_start..lt_end];
        assert!(lt.contains("<UserId>") && !lt.contains("<Repetition>"), "LogonTrigger 仅登录跑一次不带重复\n{lt}");
        assert_eq!(xml.matches("<Interval>PT5M</Interval>").count(), 1, "仅 TimeTrigger 携带 PT5M 重复\n{xml}");
        let tt_start = xml.find("<TimeTrigger>").unwrap();
        let tt_end = xml.find("</TimeTrigger>").unwrap();
        assert!(tt_start > lt_end && tt_end > tt_start, "TimeTrigger 在 LogonTrigger 之后\n{xml}");
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-16\"?>"), "{xml}");
        assert!(xml.contains("xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\""), "{xml}");
    }

    #[test]
    fn task_xml_escapes_special_characters() {
        let xml = task_xml("t", "A&B", "C:\\a&b\\x.exe --cfg <c> \"q\"").unwrap();
        assert!(xml.contains("<UserId>A&amp;B</UserId>"), "{xml}");
        assert!(xml.contains("<Command>C:\\a&amp;b\\x.exe</Command>"), "{xml}");
        assert!(xml.contains("<Arguments>--cfg &lt;c&gt; &quot;q&quot;</Arguments>"), "{xml}");
        assert!(!xml.contains("<c>"), "{xml}");
    }

    #[test]
    fn utf16le_bom_encoding_roundtrip() {
        let b = encode_utf16le_with_bom("<a/>");
        assert_eq!(&b[..2], &[0xFF, 0xFE]);
        assert_eq!(b.len(), 2 + "<a/>".encode_utf16().count() * 2);
        let units: Vec<u16> = b[2..].chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(String::from_utf16(&units).unwrap(), "<a/>");
    }

    #[test]
    fn install_task_invokes_schtasks_create_and_cleans_temp_xml() {
        let _g = XML_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let calls = RefCell::new(Vec::new());
        let r = fake_runner(0, "", &calls);
        install_task_with("rw-test-task", "\"C:\\rw\\a.exe\" start --if-desired", "PC\\alice", &r).unwrap();
        let c = calls.borrow();
        assert_eq!(c.len(), 1);
        let argv = &c[0];
        assert_eq!(argv[0], "/Create");
        assert_eq!(argv[1], "/TN");
        assert_eq!(argv[2], "rw-test-task");
        assert_eq!(argv[3], "/XML");
        assert!(argv[4].ends_with(".xml") && argv[4].contains("room-watch-watchdog"), "{argv:?}");
        assert_eq!(argv[5], "/F");
        assert!(!std::path::Path::new(&argv[4]).exists(), "临时 XML 用完应删除");
    }

    #[test]
    fn install_task_reports_schtasks_failure_with_stderr() {
        let _g = XML_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let calls = RefCell::new(Vec::new());
        let r = fake_runner(1, "ERROR: Access is denied.", &calls);
        let e = install_task_with("rw-test-task", "C:\\rw\\a.exe start", "PC\\alice", &r).unwrap_err();
        assert!(e.contains("1") && e.contains("Access is denied"), "{e}");
    }

    #[test]
    fn query_and_delete_map_exit_codes() {
        // 1. 任务本就不存在 → 幂等 Ok(false)，不再调 Delete
        let calls = RefCell::new(Vec::new());
        let missing_runner = |argv: &[String]| {
            calls.borrow_mut().push(argv.to_vec());
            assert_eq!(argv[0], "/Query", "Query 已确认不存在，不应再 Delete");
            Ok(SchtasksOutput { code: 1, stdout: String::new(), stderr: "ERROR: The system cannot find the file specified.".into() })
        };
        assert!(!delete_task_with("rw-test-task", &missing_runner).unwrap());
        assert_eq!(calls.borrow().len(), 1);

        // 2. 任务存在 + Delete 成功 → Ok(true)，顺序 Query -> Delete
        let calls2 = RefCell::new(Vec::new());
        let ok_runner = |argv: &[String]| {
            calls2.borrow_mut().push(argv.to_vec());
            Ok(SchtasksOutput { code: 0, stdout: String::new(), stderr: String::new() })
        };
        assert!(delete_task_with("rw-test-task", &ok_runner).unwrap());
        let c2 = calls2.borrow();
        assert_eq!(c2.len(), 2);
        assert_eq!(c2[0][0], "/Query");
        assert_eq!(c2[1][0], "/Delete");

        // 3. 任务存在 + Delete 非 0 → Err（带退出码与脱敏摘要）
        let fail_runner = |argv: &[String]| {
            if argv[0] == "/Query" {
                Ok(SchtasksOutput { code: 0, stdout: String::new(), stderr: String::new() })
            } else {
                Ok(SchtasksOutput { code: 5, stdout: String::new(), stderr: "ERROR: Access is denied. url=http://user:secretpw@127.0.0.1/x?token=abc".into() })
            }
        };
        let e = delete_task_with("rw-test-task", &fail_runner).unwrap_err();
        assert!(e.contains("5") && e.contains("Access is denied"), "{e}");
        assert!(!e.contains("secretpw") && !e.contains("token=abc"), "stderr 必须脱敏: {e}");
    }

    #[test]
    fn task_xml_contains_escaped_working_directory() {
        let xml = task_xml(
            WATCHDOG_TASK_NAME,
            r"PC\alice",
            r#""C:\a&b<x>\dir with space\rw-agent-cli.exe" start --if-desired"#,
        )
        .unwrap();
        assert!(
            xml.contains(r"<WorkingDirectory>C:\a&amp;b&lt;x&gt;\dir with space</WorkingDirectory>"),
            "WorkingDirectory 应为 exe 所在目录且 XML 转义:\n{xml}"
        );
    }

    /// 手动验证真实 schtasks 接受生成的 XML（`cargo test -p rw-aux -- --ignored`）。
    /// 用临时任务名，结束即删；不碰真实 `room-watch-watchdog`。
    #[test]
    #[ignore]
    fn real_schtasks_accepts_generated_xml_temp_task() {
        let task = format!("room-watch-watchdog-selftest-{}", std::process::id());
        let _ = delete_task_with(&task, &real_runner);
        let domain = std::env::var("USERDOMAIN").ok();
        let name = std::env::var("USERNAME").ok();
        let user = build_user_id(domain.as_deref(), name.as_deref());
        install_task_with(&task, "\"C:\\Windows\\System32\\cmd.exe\" /c exit 0", &user, &real_runner).unwrap();
        assert!(task_exists_with(&task, &real_runner));
        assert!(delete_task_with(&task, &real_runner).unwrap());
        assert!(!task_exists_with(&task, &real_runner));
    }
}
