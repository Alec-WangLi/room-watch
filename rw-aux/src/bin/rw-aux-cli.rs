//! rw-aux-cli：say / heartbeat / autostart。
use std::path::PathBuf;
use std::time::Duration;

use rw_aux::autostart;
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
  rw-aux-cli autostart --status | --enable | --disable [--key HKCU\\...] [--value-name N] [--command CMD] [--watchdog-command CMD] [--json]\n\
        HKCU Run 键增/删/查 + 计划任务看门狗 room-watch-watchdog（每 5 分钟幂等拉起，--json 带 watchdog_enabled/watchdog_task）；\n\
        --command 写 Run 值（建议托盘命令 `rw-app.exe --tray --root <root>`）；--watchdog-command 指定看门狗计划任务命令\n\
        （未传时回退用 --command 的值，保持旧行为）；默认只读 status，值名 room-watch\n\
\n\
通用选项:\n\
  --config P    配置文件（默认 <root>/config.yaml）\n\
  --root DIR    数据根（默认当前目录）\n\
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
            let boolean = matches!(name.as_str(), "json" | "enable" | "disable" | "status" | "test" | "help" | "force");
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

fn cmd_autostart(p: &Parsed) -> i32 {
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
    if enable {
        let command = p.opt("command").map(|s| s.to_string()).unwrap_or_else(autostart::default_command);
        let watchdog_command = watchdog_command_or(p.opt("watchdog-command"), &command);
        match autostart::enable_all_split(&subkey, value_name, &command, &watchdog_command) {
            Ok(st) => {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "action": "enable",
                            "key": st.key,
                            "value_name": st.value_name,
                            "command": command,
                            "watchdog_enabled": st.watchdog_enabled,
                            "watchdog_task": st.watchdog_task,
                            "watchdog_error": st.watchdog_error,
                        })
                    );
                } else {
                    println!(
                        "autostart enabled key={} value={} command={} watchdog_enabled={} watchdog_task={}{}",
                        st.key,
                        st.value_name,
                        command,
                        st.watchdog_enabled,
                        st.watchdog_task,
                        match &st.watchdog_error {
                            Some(e) => format!(" watchdog_error={e}"),
                            None => String::new(),
                        }
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("autostart enable 失败: {e}");
                1
            }
        }
    } else if disable {
        match autostart::disable_all(&subkey, value_name) {
            Ok(rep) => {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "ok": true,
                            "action": "disable",
                            "removed": rep.run_removed,
                            "run_removed": rep.run_removed,
                            "watchdog_removed": rep.watchdog_removed,
                            "watchdog_task": autostart::watchdog_task_name(),
                            "watchdog_error": rep.watchdog_error,
                        })
                    );
                } else {
                    println!(
                        "autostart disabled removed={} watchdog_removed={}",
                        rep.run_removed, rep.watchdog_removed
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("autostart disable 失败: {e}");
                1
            }
        }
    } else {
        match autostart::status(&subkey, value_name) {
            Ok(st) => {
                if json {
                    println!("{}", serde_json::to_string(&serde_json::json!({
                        "ok": true, "enabled": st.enabled, "key": st.key, "value_name": st.value_name, "command": st.command,
                        "watchdog_enabled": st.watchdog_enabled, "watchdog_task": st.watchdog_task, "watchdog_error": st.watchdog_error
                    })).unwrap());
                } else {
                    println!(
                        "autostart enabled={} key={} value={} command={} watchdog_enabled={} watchdog_task={}",
                        st.enabled,
                        st.key,
                        st.value_name,
                        st.command.as_deref().unwrap_or(""),
                        st.watchdog_enabled,
                        st.watchdog_task
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("autostart status 失败: {e}");
                1
            }
        }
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
}
