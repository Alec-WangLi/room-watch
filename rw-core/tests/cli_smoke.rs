//! CLI 冒烟：config show/set、event demo、outbox list、outbox drain --dry-run、notify test（不联网）。
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_rw-core-cli")
}

fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("rw-core-cli-{}-{}-{}", std::process::id(), tag, n));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

const MAIN_CFG: &str = r#"
camera:
  index: 0
  width: 1280
  future_unknown_key: true
gate:
  enabled: true
snapshot:
  dir: data/captures
vision:
  thresholds:
    high: 0.44
notify:
  channel: wecom_bot
  title: 房间有人进入
  wecom_bot:
    webhook: "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=REPLACE_ME"
    send_video: true
    video:
      max_mb: 18
  wxpusher:
    app_token: "AT_xxx_replace_me"
    uid: "UID_xxx_replace_me"
  serverchan:
    sendkey: "SCTxxx_replace_me"
outbox:
  database: var/db/outbox.db
  max_pending: 100
gallery:
  host: 127.0.0.1
  port: 8765
  token: "GALLERY-PLACEHOLDER"
storage:
  database: var/db/events.db
"#;

fn run(args: &[&str]) -> Output {
    Command::new(bin()).args(args).output().expect("spawn rw-core-cli")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

#[test]
fn cli_smoke_config_outbox_notify() {
    let dir = temp_dir("smoke");
    let cfg = dir.join("config.yaml");
    std::fs::write(&cfg, MAIN_CFG).unwrap();
    let cfg_s = cfg.to_str().unwrap();

    // --help
    let o = run(&["--help"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).contains("config show"));

    // config show：打码
    let o = run(&["--config", cfg_s, "config", "show"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("key=***"), "{s}");
    assert!(!s.contains("REPLACE_ME"), "占位凭据也不应原样出现: {s}");
    assert!(s.contains("max_pending: 100"), "{s}");
    assert!(s.contains("thresholds:"), "{s}");

    // config set：只写 local，值不回显
    let o = run(&["--config", cfg_s, "config", "set", "gallery.token=NEW-SECRET-TOKEN", "notify.wecom_bot.webhook=https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=REALKEY123"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    assert!(!stdout(&o).contains("NEW-SECRET-TOKEN"), "CLI 不应回显凭据: {}", stdout(&o));
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), MAIN_CFG, "主配置不得改动");
    let local = std::fs::read_to_string(dir.join("config.local.yaml")).unwrap();
    assert!(local.contains("NEW-SECRET-TOKEN") && local.contains("REALKEY123"), "{local}");
    assert!(!local.contains("max_pending"), "local 只含最小增量: {local}");

    // 生效 + 掩码（--json）
    let o = run(&["--config", cfg_s, "config", "show", "--json"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(!s.contains("NEW-SECRET-TOKEN") && !s.contains("REALKEY123"), "打码失败: {s}");
    assert!(s.contains("key=***"), "{s}");
    let v: serde_json::Value = serde_json::from_str(&s).unwrap();
    assert_eq!(v["gallery"]["token"], "***");
    assert_eq!(v["notify"]["channel"], "wecom_bot");

    // event demo：写事件 + 入 outbox（同一 SQLite 库 var/db/outbox.db）
    let o = run(&["--config", cfg_s, "event", "demo", "--kind", "stranger", "--hits", "3", "--prompt"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("stranger_mark_prompt"), "{s}");
    assert!(s.contains("这个陌生人已出现 3 次，是否标记身份？"), "{s}");
    assert!(dir.join("var/db/outbox.db").is_file(), "应创建 var/db/outbox.db");

    // 再来一条 owner 事件（无 prompt）
    let o = run(&["--config", cfg_s, "event", "demo", "--kind", "owner"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    assert!(stdout(&o).contains("本人进入房间"), "{}", stdout(&o));

    // outbox list
    let o = run(&["--config", cfg_s, "outbox", "list"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("status=pending") && s.contains("channel=wecom_bot"), "{s}");
    assert!(s.contains("dedup_key=stranger_mark_prompt:1"), "{s}");

    // outbox drain --dry-run：不改状态
    let o = run(&["--config", cfg_s, "outbox", "drain", "--dry-run"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("dry-run") || s.contains("无到期项"), "{s}");
    let o = run(&["--config", cfg_s, "outbox", "list"]);
    assert!(stdout(&o).contains("status=pending"), "dry-run 不应改变状态: {}", stdout(&o));

    // 不带 --dry-run 的 drain 明确拒绝（P2a 不实现投递）
    let o = run(&["--config", cfg_s, "outbox", "drain"]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("--dry-run"), "{}", stderr(&o));

    // notify test 默认不联网
    let o = run(&["--config", cfg_s, "notify", "test", "--channel", "wecom_bot"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("未联网"), "{s}");
    assert!(s.contains("key=***"), "{s}");
    assert!(!s.contains("REALKEY123"), "notify test 泄漏 key: {s}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t8b_config_show_includes_ui_section_yaml_and_json_masks_secrets() {
    let dir = temp_dir("t8b-show-ui");
    let cfg = dir.join("config.yaml");
    std::fs::write(&cfg, MAIN_CFG).unwrap();
    std::fs::write(
        dir.join("config.local.yaml"),
        "ui:\n  theme: dark\n  refresh_ms: 3000\nnotify:\n  wxpusher:\n    app_token: \"LOCAL-TOKEN-XYZ\"\n",
    )
    .unwrap();
    let cfg_s = cfg.to_str().unwrap();
    // yaml 形态必须包含 ui 段
    let o = run(&["--config", cfg_s, "config", "show"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    assert!(s.contains("ui:"), "config show 丢失 ui 段: {s}");
    assert!(s.contains("theme: dark"), "{s}");
    // 敏感叶子仍走既有打码规则
    assert!(s.contains("key=***"), "{s}");
    assert!(!s.contains("LOCAL-TOKEN-XYZ") && !s.contains("REPLACE_ME"), "show 泄漏凭据: {s}");
    // json 形态同样保留 ui
    let o = run(&["--config", cfg_s, "config", "show", "--json"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    let s = stdout(&o);
    let v: serde_json::Value = serde_json::from_str(&s).unwrap();
    assert!(v.get("ui").is_some() && v["ui"]["theme"] == "dark", "json show 丢失 ui: {s}");
    assert_eq!(v["notify"]["wxpusher"]["app_token"], "***");
    assert!(!s.contains("LOCAL-TOKEN-XYZ"), "json show 泄漏凭据: {s}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t8b_config_set_rejects_bad_type_and_unknown_section_without_write() {
    let dir = temp_dir("t8b-set-validate");
    let cfg = dir.join("config.yaml");
    std::fs::write(&cfg, MAIN_CFG).unwrap();
    std::fs::write(dir.join("config.local.yaml"), "gallery:\n  port: 8765\n").unwrap();
    let cfg_s = cfg.to_str().unwrap();
    // 坏类型值拒绝且文件内容不变
    let before = std::fs::read_to_string(dir.join("config.local.yaml")).unwrap();
    let o = run(&["--config", cfg_s, "config", "set", "monitor.heartbeat_interval_seconds=abc"]);
    assert!(!o.status.success(), "坏类型值必须拒绝: {}", stdout(&o));
    let err = stderr(&o);
    assert!(err.contains("heartbeat_interval_seconds"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.join("config.local.yaml")).unwrap(),
        before,
        "校验失败不得落盘"
    );
    // 未知顶层段拒绝
    let o = run(&["--config", cfg_s, "config", "set", "not_a_section.foo=1"]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("not_a_section"), "{}", stderr(&o));
    assert_eq!(
        std::fs::read_to_string(dir.join("config.local.yaml")).unwrap(),
        before,
        "未知段不得落盘"
    );
    // 合法值仍可通过（回归）
    let o = run(&["--config", cfg_s, "config", "set", "gallery.port=8899"]);
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    let s = std::fs::read_to_string(dir.join("config.local.yaml")).unwrap();
    assert!(s.contains("8899"), "{s}");
    let _ = std::fs::remove_dir_all(&dir);
}

