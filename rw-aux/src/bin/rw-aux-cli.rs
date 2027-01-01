//! rw-aux-cli：say / heartbeat / autostart。
use std::path::{Path, PathBuf};
use std::time::Duration;

use rw_aux::autostart;
use rw_aux::watchdog::{self, Runner};
use rw_aux::heartbeat::{ping_once, HeartbeatConfig};
use rw_aux::voice::{forced_say_config, say_blocking, VoiceConfig};

fn usage() -> &'static str {
    "rw-aux-cli —— room-watch 外围工具（语音播报 / 外部心跳 / 开机自启）\n\
\n\
用法:\n\
  rw-aux-cli say --text \"播报内容\" [--config P] [--root DIR] [--json] [--force]\n\
        同步播报一句（SAPI，可听性需人耳确认）；语音关闭返回非 0（--force 仅供试听强制播报）\n\
  rw-aux-cli heartbeat --test [--url URL] [--timeout SECS] [--config P] [--root DIR] [--json]\n\
        发一次心跳 GET（默认用配置 monitor.heartbeat_url / heartbeat_timeout_seconds）\n\
  rw-aux-cli autostart --status | --enable | --disable [--key HKCU\\...] [--value-name N] [--command CMD] [--watchdog-command CMD] [--app-dir DIR] [--root DIR] [--registry-only] [--json]\n\
        HKCU Run 键增/删/查 + 计划任务看门狗（每 5 分钟幂等拉起，--json 带 watchdog_enabled/watchdog_task/watchdog_queried）；\n\
        --registry-only 只读写指定 HKCU Run 启动项，完全不读/写/删计划任务（JSON watchdog_queried=false，仅操作启动项）；\n\
        非默认 --key 派生独立任务名 room-watch-watchdog-test-<hash>，正式默认键用 room-watch-watchdog；\n\
        --app-dir DIR 指定程序目录（Run=<DIR>\\rw-app.exe --tray，看门狗=<DIR>\\rw-agent-cli.exe start --if-desired ...）；\n\
        默认 Run 用托盘命令，默认看门狗命令带 --if-desired（显式只传 --command 时看门狗回退该值）；默认只读 status，值名 room-watch\n\
\n\
通用选项:\n\
  --config P    配置文件（默认 <root>/config.yaml）\n\
  --root DIR    数据根（autostart 默认 --root > RW_ROOT > 安装版 LOCALAPPDATA\\room-watch > exe 所在目录）\n\
  -h, --help    显示帮助"
}

struct Parsed {
    cmd: String,
    flags: Vec<String>,
    opts: Vec<(String, String)>,
}

impl Parsed {
    fn has(&self, k: &str) -> bool {
        self.flags.iter().any(|f| f == k)
    }
    fn opt(&self, k: &str) -> Option<&str> {
        self.opts.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }
}

fn parse_args(args: &[String]) -> Result<Parsed, String> {
    let mut cmd = String::new();
    let mut flags = Vec::new();
    let mut opts = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(rest) = a.strip_prefix("--") {
            let (name, inline) = match rest.split_once('=') {
                Some((n, v)) => (n.to_string(), Some(v.to_string())),
                None => (rest.to_string(), None),
            };
            let boolean = matches!(name.as_str(), "json" | "enable" | "disable" | "status" | "test" | "help" | "force" | "registry-only");
            if boolean {
                if inline.is_some() {
                    return Err(format!("开关 --{name} 不接受取值"));
                }
                flags.push(name);
            } else {
                let val = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        match args.get(i) {
                            Some(v) => v.clone(),
                            None => return Err(format!("选项 --{name} 缺少取值")),
                        }
                    }
                };
                if val.is_empty() {
                    return Err(format!("选项 --{name} 取值不能为空"));
                }
                opts.push((name, val));
            }
        } else if cmd.is_empty() {
            cmd = a.clone();
        } else {
            return Err(format!("多余的参数: {a}"));
        }
        i += 1;
    }
    if cmd.is_empty() && !flags.iter().any(|f| f == "help") {
        return Err("缺少命令".into());
    }
    Ok(Parsed { cmd, flags, opts })
}

struct Ctx {
    root: PathBuf,
    config: PathBuf,
}

fn ctx_of(p: &Parsed) -> Ctx {
    let root = p.opt("root").map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let config = match p.opt("config") {
        Some(c) => {
            let cp = PathBuf::from(c);
            if cp.is_absolute() { cp } else { root.join(cp) }
        }
        None => root.join("config.yaml"),
    };
    Ctx { root, config }
}

fn load_app(ctx: &Ctx) -> Result<rw_core::config::AppConfig, String> {
    if !ctx.config.is_file() {
        return Err(format!("找不到配置文件: {}", ctx.config.display()));
    }
    rw_core::load_config_with_root(&ctx.config, Some(&ctx.root))
}

fn cmd_say(p: &Parsed) -> i32 {
    let ctx = ctx_of(p);
    let app = match load_app(&ctx) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("say 失败: {e}");
            return 1;
        }
    };
    let cfg = forced_say_config(&VoiceConfig::from_app_config(&app), p.has("force"));
    let text = p.opt("text").unwrap_or(cfg.text.as_str()).to_string();
    let started = std::time::Instant::now();
    match say_blocking(&cfg, &text) {
        Ok(()) => {
            let ms = started.elapsed().as_millis();
            if p.has("json") {
                println!(
                    "{}",
                    serde_json::json!({
                        "ok": true,
                        "text": text,
                        "rate": cfg.rate,
                        "volume": cfg.volume,
                        "voice_contains": cfg.voice_contains,
                        "volume_mode": cfg.effective_volume_mode(),
                        "touches_system_volume": cfg.touches_system_volume(),
                        "elapsed_ms": ms,
                        "audible_verified": false,
                    })
                );
            } else {
                println!(
                    "say ok text_len={} rate={} volume={} voice_contains={} volume_mode={} elapsed_ms={ms} 备注=可听性未验证（需人耳）",
                    text.chars().count(),
                    cfg.rate,
                    cfg.volume,
                    cfg.voice_contains,
                    cfg.effective_volume_mode()
                );
            }
            0
        }
        Err(e) => {
            if p.has("json") {
                println!("{}", serde_json::json!({"ok": false, "error": e, "audible_verified": false}));
            } else {
                eprintln!("say 失败: {e}");
            }
            1
        }
    }
}

fn cmd_heartbeat(p: &Parsed) -> i32 {
    if !p.has("test") {
        eprintln!("用法: rw-aux-cli heartbeat --test [--url URL] [--timeout SECS]");
        return 2;
    }
    let timeout_override = p.opt("timeout").and_then(|s| s.trim().parse::<u64>().ok());
    let (url, timeout) = match p.opt("url") {
        Some(u) => (u.trim().to_string(), timeout_override.unwrap_or(10)),
        None => {
            let ctx = ctx_of(p);
            let app = match load_app(&ctx) {
                Ok(a) => a,
                Err(e) => {
                    eprintln!("heartbeat 失败: {e}");
                    return 1;
                }
            };
            let c = HeartbeatConfig::from_app_config(&app);
            (c.url, timeout_override.unwrap_or(c.timeout_seconds))
        }
    };
    if url.is_empty() {
        if p.has("json") {
            println!("{}", serde_json::json!({"ok": false, "message": "还没有配置 monitor.heartbeat_url"}));
        } else {
            println!("还没有配置 monitor.heartbeat_url");
        }
        return 1;
    }
    let started = std::time::Instant::now();
    match ping_once(&url, timeout) {
        Ok(status) => {
            let ms = started.elapsed().as_millis();
            if p.has("json") {
                println!("{}", serde_json::json!({"ok": true, "status": status, "elapsed_ms": ms}));
            } else {
                println!("heartbeat ok status={status} elapsed_ms={ms}");
            }
            0
        }
        Err(e) => {
            if p.has("json") {
                println!("{}", serde_json::json!({"ok": false, "error": e}));
            } else {
                eprintln!("heartbeat 失败: {e}");
            }
            1
        }
    }
}

/// 看门狗计划任务命令：显式传了非空 `--watchdog-command` 用之，否则回退 `--command`（纯函数，便于单测）。
fn watchdog_command_or(opt: Option<&str>, run_command: &str) -> String {
    match opt {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => run_command.to_string(),
    }
}

fn non_empty_opt(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

/// autostart 数据根优先级（纯函数）：CLI `--root` > `RW_ROOT` > 安装版 `<LOCALAPPDATA>/room-watch` > exe 所在目录 > cwd 兜底。
fn autostart_default_root(
    exe_path: &Path,
    cli_root: Option<&str>,
    env_root: Option<&str>,
    localappdata: Option<&str>,
    cwd_fallback: &Path,
) -> PathBuf {
    if let Some(r) = non_empty_opt(cli_root) {
        return PathBuf::from(r);
    }
    if let Some(r) = non_empty_opt(env_root) {
        return PathBuf::from(r);
    }
    let exe_dir = exe_path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = exe_dir {
        if dir.join("installed.flag").is_file() {
            if let Some(la) = non_empty_opt(localappdata) {
                return PathBuf::from(la).join("room-watch");
            }
        }
        return dir.to_path_buf();
    }
    cwd_fallback.to_path_buf()
}

/// `--app-dir` / 默认命令组合（纯函数）：显式 `--command`/`--watchdog-command` 优先于 `--app-dir`。
fn autostart_commands_for(
    cli_command: Option<&str>,
    cli_wd_command: Option<&str>,
    app_dir: Option<&Path>,
    root: &Path,
    exe_dir: &Path,
) -> (String, String) {
    let dir = app_dir.unwrap_or(exe_dir);
    let run = match non_empty_opt(cli_command) {
        Some(c) => c.to_string(),
        None if app_dir.is_some() => autostart::build_tray_run_command(&dir.join("rw-app.exe"), root),
        None => autostart::build_run_command(&dir.join("rw-app.exe"), root),
    };
    let wd = match non_empty_opt(cli_wd_command) {
        Some(w) => w.to_string(),
        None if non_empty_opt(cli_command).is_some() && app_dir.is_none() => run.clone(),
        None => autostart::build_watchdog_start_command(&dir.join("rw-agent-cli.exe"), root),
    };
    (run, wd)
}

fn autostart_enable_result_to_json_and_code(
    st: &autostart::AutostartStatus,
    watchdog_queried: bool,
) -> (serde_json::Value, i32) {
    let wd_err = st.watchdog_error.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let wd_ok = if watchdog_queried { st.watchdog_enabled && wd_err.is_none() } else { wd_err.is_none() };
    let ok = wd_ok;
    let message = if ok {
        "开机自启已开启".to_string()
    } else if st.enabled {
        "启动项已开启，但看门狗任务未生效".to_string()
    } else {
        "开机自启未完成全部设置".to_string()
    };
    let error = if ok { None } else { wd_err.map(str::to_string).or_else(|| Some(message.clone())) };
    let mut v = serde_json::json!({
        "ok": ok,
        "action": "enable",
        "enabled": st.enabled,
        "key": st.key,
        "value_name": st.value_name,
        "command": st.command,
        "message": message,
        "error": error,
        "watchdog_enabled": if watchdog_queried { serde_json::json!(st.watchdog_enabled) } else { serde_json::Value::Null },
        "watchdog_task": st.watchdog_task,
        "watchdog_error": st.watchdog_error,
    });
    if let Some(obj) = v.as_object_mut() {
        obj.insert("watchdog_queried".into(), serde_json::json!(watchdog_queried));
    }
    (v, if ok { 0 } else { 1 })
}

/// disable 失败 JSON 纯映射（`enabled` 由调用方回读真实 Run 状态填入）。
fn autostart_disable_error_json(err: &str, enabled: bool, watchdog_queried: bool) -> serde_json::Value {
    serde_json::json!({"ok": false, "enabled": enabled, "action": "disable", "error": err, "watchdog_queried": watchdog_queried})
}

/// 仅读取 HKCU Run 注册表值判断启动项是否开启：绝不调用 `autostart::status` 或任何计划任务 runner。
fn read_run_enabled(subkey: &str, value_name: &str) -> bool {
    autostart::query(subkey, value_name).ok().flatten().map(|c| !c.is_empty()).unwrap_or(false)
}

fn autostart_disable_result_to_json_and_code(
    rep: &autostart::DisableReport,
    enabled: bool,
    watchdog_task: &str,
    watchdog_queried: bool,
) -> (serde_json::Value, i32) {
    let wd_err = rep.watchdog_error.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let ok = wd_err.is_none();
    let message = if ok {
        "开机自启已关闭".to_string()
    } else if enabled {
        "启动项移除结果异常，且看门狗移除失败".to_string()
    } else {
        "启动项已关闭，但看门狗移除失败".to_string()
    };
    let error = if ok { None } else { wd_err.map(str::to_string) };
    let mut v = serde_json::json!({
        "ok": ok,
        "action": "disable",
        "enabled": enabled,
        "removed": rep.run_removed,
        "run_removed": rep.run_removed,
        "message": message,
        "error": error,
        "watchdog_removed": if watchdog_queried { serde_json::json!(rep.watchdog_removed) } else { serde_json::Value::Null },
        "watchdog_task": watchdog_task,
        "watchdog_error": rep.watchdog_error,
    });
    if let Some(obj) = v.as_object_mut() {
        obj.insert("watchdog_queried".into(), serde_json::json!(watchdog_queried));
    }
    (v, if ok { 0 } else { 1 })
}

fn emit_autostart(json: bool, value: &serde_json::Value, text: &str) {
    if json {
        println!("{}", serde_json::to_string(value).unwrap_or_else(|_| value.to_string()));
    } else {
        println!("{text}");
    }
}

fn cmd_autostart(p: &Parsed) -> i32 {
    cmd_autostart_with(p, &watchdog::real_runner)
}

fn cmd_autostart_with(p: &Parsed, runner: Runner<'_>) -> i32 {
    use serde_json::Value;

    let enable = p.has("enable");
    let disable = p.has("disable");
    let status = p.has("status");
    let n = enable as u8 + disable as u8 + status as u8;
    if n > 1 {
        eprintln!("--enable / --disable / --status 只能选一个");
        return 2;
    }
    let key_raw = p.opt("key").unwrap_or(autostart::DEFAULT_KEY);
    let subkey = match autostart::parse_reg_key(key_raw) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("autostart 失败: {e}");
            return 2;
        }
    };
    let value_name = p.opt("value-name").unwrap_or(autostart::DEFAULT_VALUE_NAME);
    let json = p.has("json");
    let registry_only = p.has("registry-only");
    let task_name = autostart::watchdog_task_name_for_subkey(&subkey);

    if enable {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rw-aux-cli.exe"));
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let env_root = std::env::var("RW_ROOT").ok();
        let localappdata = std::env::var("LOCALAPPDATA").ok();
        let root = autostart_default_root(&exe, p.opt("root"), env_root.as_deref(), localappdata.as_deref(), &cwd);
        let exe_dir = exe.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let app_dir = p.opt("app-dir").map(PathBuf::from);

        let run_cmd = match non_empty_opt(p.opt("command")) {
            Some(c) => Ok(c.to_string()),
            None if app_dir.is_some() => Ok(autostart_commands_for(None, None, app_dir.as_deref(), &root, exe_dir).0),
            None if registry_only => Ok(autostart::build_run_command(&exe_dir.join("rw-app.exe"), &root)),
            None => autostart::default_run_command(&root),
        };
        let run_cmd = match run_cmd {
            Ok(c) => c,
            Err(e) => {
                eprintln!("autostart enable 默认命令失败: {e}");
                if json {
                    println!("{}", serde_json::json!({"ok": false, "enabled": false, "action": "enable", "error": e, "message": "生成默认自启命令失败", "watchdog_queried": false}));
                }
                return 1;
            }
        };

        if registry_only {
            return match autostart::enable(&subkey, value_name, &run_cmd) {
                Ok(()) => {
                    let enabled = autostart::query(&subkey, value_name).ok().flatten().map(|c| !c.is_empty()).unwrap_or(false);
                    let st = autostart::AutostartStatus {
                        key: format!("HKCU\\{subkey}"),
                        value_name: value_name.to_string(),
                        enabled,
                        command: Some(run_cmd.clone()),
                        watchdog_enabled: false,
                        watchdog_task: task_name.clone(),
                        watchdog_error: None,
                    };
                    let (v, code) = autostart_enable_result_to_json_and_code(&st, false);
                    emit_autostart(
                        json,
                        &v,
                        &format!("autostart 仅写启动项 enabled={enabled} key={} value={value_name} command={run_cmd}（未操作计划任务）", st.key),
                    );
                    code
                }
                Err(e) => {
                    eprintln!("autostart enable 写启动项失败: {e}");
                    if json {
                        println!("{}", serde_json::json!({"ok": false, "enabled": false, "action": "enable", "error": e, "watchdog_queried": false}));
                    }
                    1
                }
            };
        }

        let wd_cmd = match non_empty_opt(p.opt("watchdog-command")) {
            Some(w) => w.to_string(),
            None if non_empty_opt(p.opt("command")).is_some() && app_dir.is_none() => watchdog_command_or(None, &run_cmd),
            None => {
                let agent_dir = app_dir.as_deref().unwrap_or(exe_dir);
                let candidate = agent_dir.join("rw-agent-cli.exe");
                if app_dir.is_some() {
                    autostart_commands_for(None, None, app_dir.as_deref(), &root, exe_dir).1
                } else if candidate.is_file() {
                    autostart::build_watchdog_start_command(&candidate, &root)
                } else if app_dir.is_none() {
                    match autostart::default_watchdog_command(&root) {
                        Ok(c) => c,
                        Err(e) => {
                            eprintln!("autostart enable 默认看门狗命令失败: {e}");
                            if json {
                                println!("{}", serde_json::json!({"ok": false, "enabled": false, "action": "enable", "error": e, "message": "生成默认看门狗命令失败", "watchdog_queried": false}));
                            }
                            return 1;
                        }
                    }
                } else {
                    autostart::build_watchdog_start_command(&candidate, &root)
                }
            }
        };

        return match autostart::enable_all_split_named_with(&subkey, value_name, &run_cmd, &wd_cmd, &task_name, runner) {
            Ok(st) => {
                let (v, code) = autostart_enable_result_to_json_and_code(&st, true);
                let text = format!(
                    "autostart enable ok={} enabled={} key={} value={} command={} watchdog_enabled={} watchdog_task={}{}",
                    v["ok"], st.enabled, st.key, st.value_name, run_cmd, st.watchdog_enabled, st.watchdog_task,
                    st.watchdog_error.as_deref().map(|e| format!(" watchdog_error={e}")).unwrap_or_default()
                );
                emit_autostart(json, &v, &text);
                code
            }
            Err(e) => {
                eprintln!("autostart enable 失败: {e}");
                if json {
                    println!("{}", serde_json::json!({"ok": false, "enabled": false, "action": "enable", "error": e, "watchdog_queried": true}));
                }
                1
            }
        };
    }

    if disable {
        if registry_only {
            return match autostart::disable(&subkey, value_name) {
                Ok(run_removed) => {
                    let enabled = autostart::query(&subkey, value_name).ok().flatten().map(|c| !c.is_empty()).unwrap_or(false);
                    let rep = autostart::DisableReport { run_removed, watchdog_removed: false, watchdog_error: None };
                    let (v, code) = autostart_disable_result_to_json_and_code(&rep, enabled, &task_name, false);
                    emit_autostart(
                        json,
                        &v,
                        &format!("autostart 仅删启动项 key=HKCU\\{subkey} value={value_name} enabled={enabled}（未操作计划任务）"),
                    );
                    code
                }
                Err(e) => {
                    eprintln!("autostart disable 写注册表失败: {e}");
                    if json {
                        let enabled = read_run_enabled(&subkey, value_name);
                        println!("{}", autostart_disable_error_json(&e, enabled, false));
                    }
                    1
                }
            };
        }
        return match autostart::disable_all_named_with(&subkey, value_name, &task_name, runner) {
            Ok(rep) => {
                let enabled = autostart::query(&subkey, value_name).ok().flatten().map(|c| !c.is_empty()).unwrap_or(false);
                let (v, code) = autostart_disable_result_to_json_and_code(&rep, enabled, &task_name, true);
                let text = format!(
                    "autostart disable ok={} enabled={} removed={} watchdog_removed={}{}",
                    v["ok"], enabled, rep.run_removed, rep.watchdog_removed,
                    rep.watchdog_error.as_deref().map(|e| format!(" watchdog_error={e}")).unwrap_or_default()
                );
                emit_autostart(json, &v, &text);
                code
            }
            Err(e) => {
                eprintln!("autostart disable 失败: {e}");
                if json {
                    let enabled = read_run_enabled(&subkey, value_name);
                    println!("{}", autostart_disable_error_json(&e, enabled, true));
                }
                1
            }
        };
    }

    if status {
        if registry_only {
            return match autostart::query(&subkey, value_name) {
                Ok(command) => {
                    let enabled = command.as_ref().map(|c| !c.is_empty()).unwrap_or(false);
                    let mut v = serde_json::json!({
                        "ok": true, "enabled": enabled, "key": format!("HKCU\\{subkey}"), "value_name": value_name,
                        "command": command, "watchdog_enabled": Value::Null, "watchdog_task": task_name, "watchdog_error": Value::Null
                    });
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("watchdog_queried".into(), serde_json::json!(false));
                    }
                    emit_autostart(
                        json,
                        &v,
                        &format!("autostart 启动项 enabled={enabled} key=HKCU\\{subkey} value={value_name}（仅查询启动项，未查询计划任务）"),
                    );
                    0
                }
                Err(e) => {
                    eprintln!("autostart status 失败: {e}");
                    1
                }
            };
        }
        return match autostart::status_named_with(&subkey, value_name, &task_name, runner) {
            Ok(st) => {
                let mut v = serde_json::json!({
                    "ok": true, "enabled": st.enabled, "key": st.key, "value_name": st.value_name, "command": st.command,
                    "watchdog_enabled": st.watchdog_enabled, "watchdog_task": st.watchdog_task, "watchdog_error": st.watchdog_error
                });
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("watchdog_queried".into(), serde_json::json!(true));
                }
                emit_autostart(
                    json,
                    &v,
                    &format!(
                        "autostart enabled={} key={} value={} command={} watchdog_enabled={} watchdog_task={}",
                        st.enabled, st.key, st.value_name, st.command.as_deref().unwrap_or(""), st.watchdog_enabled, st.watchdog_task
                    ),
                );
                0
            }
            Err(e) => {
                eprintln!("autostart status 失败: {e}");
                1
            }
        };
    }

    // 默认只读 status
    cmd_autostart_with_status_default(p, runner, &subkey, value_name, &task_name)
}

fn cmd_autostart_with_status_default(
    p: &Parsed,
    runner: Runner<'_>,
    subkey: &str,
    value_name: &str,
    task_name: &str,
) -> i32 {
    let json = p.has("json");
    if p.has("registry-only") {
        return match autostart::query(subkey, value_name) {
            Ok(command) => {
                let enabled = command.as_ref().map(|c| !c.is_empty()).unwrap_or(false);
                let mut v = serde_json::json!({
                    "ok": true, "enabled": enabled, "key": format!("HKCU\\{subkey}"), "value_name": value_name,
                    "command": command, "watchdog_enabled": serde_json::Value::Null, "watchdog_task": task_name, "watchdog_error": serde_json::Value::Null
                });
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("watchdog_queried".into(), serde_json::json!(false));
                }
                emit_autostart(json, &v, &format!("autostart 启动项 enabled={enabled}（仅查询启动项）"));
                0
            }
            Err(e) => { eprintln!("autostart status 失败: {e}"); 1 }
        };
    }
    match autostart::status_named_with(subkey, value_name, task_name, runner) {
        Ok(st) => {
            let mut v = serde_json::json!({
                "ok": true, "enabled": st.enabled, "key": st.key, "value_name": st.value_name, "command": st.command,
                "watchdog_enabled": st.watchdog_enabled, "watchdog_task": st.watchdog_task, "watchdog_error": st.watchdog_error
            });
            if let Some(obj) = v.as_object_mut() {
                obj.insert("watchdog_queried".into(), serde_json::json!(true));
            }
            emit_autostart(json, &v, &format!("autostart enabled={}", st.enabled));
            0
        }
        Err(e) => { eprintln!("autostart status 失败: {e}"); 1 }
    }
}

fn run(args: &[String]) -> i32 {
    let p = match parse_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("参数错误: {e}\n\n{}", usage());
            return 2;
        }
    };
    if p.has("help") {
        println!("{}", usage());
        return 0;
    }
    match p.cmd.as_str() {
        "say" => cmd_say(&p),
        "heartbeat" => cmd_heartbeat(&p),
        "autostart" => cmd_autostart(&p),
        other => {
            eprintln!("未知命令: {other}\n\n{}", usage());
            2
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = run(&args);
    // 这里不 sleep：say 已经同步播完；退出前无需额外等待
    let _ = Duration::from_millis(0);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn autostart_watchdog_command_parses_and_falls_back() {
        let p = parse_args(&s(&[
            "autostart", "--enable", "--command", "run-cmd", "--watchdog-command", "wd-cmd",
        ]))
        .unwrap();
        assert_eq!(p.opt("command"), Some("run-cmd"));
        assert_eq!(p.opt("watchdog-command"), Some("wd-cmd"));
        assert_eq!(watchdog_command_or(p.opt("watchdog-command"), "run-cmd"), "wd-cmd");

        // 未传 --watchdog-command → 回退 run_command（保持旧行为）
        let p2 = parse_args(&s(&["autostart", "--enable", "--command", "run-cmd"])).unwrap();
        assert_eq!(p2.opt("watchdog-command"), None);
        assert_eq!(watchdog_command_or(p2.opt("watchdog-command"), "run-cmd"), "run-cmd");
        assert_eq!(watchdog_command_or(Some("  "), "run-cmd"), "run-cmd");

        // --watchdog-command=... 内联形式也支持
        let p3 = parse_args(&s(&["autostart", "--enable", "--command=run", "--watchdog-command=wd-z"])).unwrap();
        assert_eq!(watchdog_command_or(p3.opt("watchdog-command"), "run"), "wd-z");

        // 缺取值报错，不触碰注册表/计划任务
        assert!(parse_args(&s(&["autostart", "--enable", "--watchdog-command"])).is_err());
        assert!(parse_args(&s(&["autostart", "--enable", "--watchdog-command", ""])).is_err());
    }

    #[test]
    fn registry_only_branch_calls_zero_task_runner_and_normal_branch_uses_derived_tn() {
        use rw_aux::watchdog::{Runner, SchtasksOutput};
        use std::cell::RefCell;
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sub = format!(r"Software\room-watch-autostart-test-cli-{}", std::process::id());
        let full_key = format!("HKCU\\{sub}");
        let calls = RefCell::new(Vec::new());
        let fake = |argv: &[String]| -> Result<SchtasksOutput, String> {
            calls.borrow_mut().push(argv.to_vec());
            Ok(SchtasksOutput { code: 0, stdout: String::new(), stderr: String::new() })
        };
        let r: Runner<'_> = &fake;
        let key_args = ["--key", full_key.as_str(), "--value-name", "v-t8a", "--command", "\"C:\\fake\\rw-app.exe\" --tray"];

        let mut a = s(&["autostart", "--enable", "--registry-only", "--json"]);
        a.extend(s(&key_args));
        assert_eq!(cmd_autostart_with(&parse_args(&a).unwrap(), r), 0);
        assert_eq!(calls.borrow().len(), 0, "registry-only enable 0 次 task runner");

        let mut st = s(&["autostart", "--status", "--registry-only", "--json"]);
        st.extend(s(&key_args));
        assert_eq!(cmd_autostart_with(&parse_args(&st).unwrap(), r), 0);
        assert_eq!(calls.borrow().len(), 0, "registry-only status 0 次 task runner");

        // 正常分支调 fake runner 且 /TN 为派生隔离任务名
        let mut en = s(&["autostart", "--enable", "--watchdog-command", "\"C:\\fake\\rw-agent-cli.exe\" start --if-desired", "--json"]);
        en.extend(s(&key_args));
        assert_eq!(cmd_autostart_with(&parse_args(&en).unwrap(), r), 0);
        assert!(calls.borrow().len() > 0, "正常分支应调用 fake task runner");
        let expected_tn = autostart::watchdog_task_name_for_subkey(&sub);
        assert_ne!(expected_tn, "room-watch-watchdog");
        for argv in calls.borrow().iter() {
            let i = argv.iter().position(|x| x == "/TN").unwrap();
            assert_eq!(argv[i + 1], expected_tn);
        }

        calls.borrow_mut().clear();
        let mut d = s(&["autostart", "--disable", "--registry-only", "--json"]);
        d.extend(s(&key_args));
        assert_eq!(cmd_autostart_with(&parse_args(&d).unwrap(), r), 0);
        assert_eq!(calls.borrow().len(), 0, "registry-only disable 0 次 task runner");
        let _ = autostart::delete_key(&sub);
    }

    #[test]
    fn autostart_result_mapping_reports_partial_failures_with_exit_1() {
        let st = autostart::AutostartStatus {
            key: "HKCU\\x".into(),
            value_name: "room-watch".into(),
            enabled: true,
            command: Some("run".into()),
            watchdog_enabled: false,
            watchdog_task: "t".into(),
            watchdog_error: Some("create failed".into()),
        };
        let (j, code) = autostart_enable_result_to_json_and_code(&st, true);
        assert_eq!(code, 1);
        assert_eq!(j["ok"], false);
        assert_eq!(j["enabled"], true);
        assert_eq!(j["watchdog_enabled"], false);
        assert_eq!(j["watchdog_queried"], true);
        assert_eq!(j["watchdog_error"], "create failed");
        assert!(j["message"].as_str().unwrap().contains("看门狗"));

        st2_ok(&st);

        let rep = autostart::DisableReport { run_removed: true, watchdog_removed: false, watchdog_error: Some("delete failed".into()) };
        let (dj, dcode) = autostart_disable_result_to_json_and_code(&rep, false, "t", true);
        assert_eq!(dcode, 1);
        assert_eq!(dj["ok"], false);
        assert_eq!(dj["enabled"], false, "disable 如实回读 enabled");
        assert_eq!(dj["watchdog_error"], "delete failed");

        let rep_ok = autostart::DisableReport { run_removed: true, watchdog_removed: true, watchdog_error: None };
        let (oj, ocode) = autostart_disable_result_to_json_and_code(&rep_ok, false, "t", true);
        assert_eq!(ocode, 0);
        assert_eq!(oj["ok"], true);
        assert_eq!(oj["enabled"], false);
    }

    fn st2_ok(st: &autostart::AutostartStatus) {
        let mut ok_st = st.clone();
        ok_st.watchdog_enabled = true;
        ok_st.watchdog_error = None;
        let (j, code) = autostart_enable_result_to_json_and_code(&ok_st, false);
        assert_eq!(code, 0);
        assert_eq!(j["ok"], true);
        assert_eq!(j["watchdog_queried"], false);
    }

    #[test]
    fn disable_error_json_uses_registry_readback_not_hardcoded_enabled() {
        let v1 = autostart_disable_error_json("reg denied", false, true);
        assert_eq!(v1["ok"], serde_json::json!(false));
        assert_eq!(v1["enabled"], serde_json::json!(false), "Run 已删但看门狗 Err 时 enabled 必须如实为 false");
        assert_eq!(v1["watchdog_queried"], serde_json::json!(true));
        let v2 = autostart_disable_error_json("reg denied", true, false);
        assert_eq!(v2["enabled"], serde_json::json!(true));
        assert_eq!(v2["watchdog_queried"], serde_json::json!(false));

        let sub = format!(r"Software\room-watch-autostart-test-diserr-{}", std::process::id());
        let val = "v-diserr";
        let _ = autostart::disable(&sub, val);
        assert!(!read_run_enabled(&sub, val), "注册表无值时纯注册表读取应为 false（不查计划任务）");
        autostart::enable(&sub, val, "cmd-run").unwrap();
        assert!(read_run_enabled(&sub, val));
        autostart::disable(&sub, val).unwrap();
        assert!(!read_run_enabled(&sub, val));
        let _ = autostart::delete_key(&sub);
    }

    #[test]
    fn autostart_default_root_and_app_dir_commands() {
        let tmp = std::env::temp_dir().join(format!("rw-t8a-root-{}", std::process::id()));
        let app = tmp.join("app");
        std::fs::create_dir_all(&app).unwrap();
        let exe = app.join("rw-aux-cli.exe");
        let cwd = Path::new("C:\\should-not-be-cwd");
        std::fs::write(app.join("installed.flag"), "installed=1").unwrap();
        assert_eq!(autostart_default_root(&exe, Some(" D:\\cli "), Some("D:\\env"), Some("C:\\LA"), cwd), PathBuf::from("D:\\cli"));
        assert_eq!(autostart_default_root(&exe, None, Some("D:\\env"), Some("C:\\LA"), cwd), PathBuf::from("D:\\env"));
        assert_eq!(autostart_default_root(&exe, None, None, Some("C:\\LA"), cwd), PathBuf::from("C:\\LA").join("room-watch"));
        assert_eq!(autostart_default_root(&exe, None, None, None, cwd), app);
        assert_ne!(autostart_default_root(&exe, None, None, None, cwd), cwd);
        let _ = std::fs::remove_dir_all(&tmp);

        let root = Path::new(r"D:\Root With Space");
        let app_dir = Path::new(r"C:\New Install\room-watch");
        let (run, wd) = autostart_commands_for(None, None, Some(app_dir), root, Path::new(r"C:\Other"));
        assert_eq!(run, r#""C:\New Install\room-watch\rw-app.exe" --tray --root "D:\Root With Space""#);
        assert_eq!(wd, r#""C:\New Install\room-watch\rw-agent-cli.exe" start --if-desired --root "D:\Root With Space" --config "D:\Root With Space\config.yaml""#);
        // 显式 --command 高于 --app-dir；显式 --watchdog-command 高于回退
        let (r2, w2) = autostart_commands_for(Some("custom-run"), Some("custom-wd"), Some(app_dir), root, Path::new(r"C:\Other"));
        assert_eq!((r2.as_str(), w2.as_str()), ("custom-run", "custom-wd"));
    }
}
