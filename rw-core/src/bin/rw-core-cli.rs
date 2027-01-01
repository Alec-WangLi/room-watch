//! rw-core-cli：离线可测的命令行入口（不联网，除非显式 `--send`）。
use rw_core::config::{effective_channels, load_config_with_root, set_local_value, AppConfig};
use rw_core::event::EventRecord;
use rw_core::notify::{build_channel, http::UreqTransport, Message};
use rw_core::outbox::Outbox;
use rw_core::policy::{compose_enter, EnterSignal};
use rw_core::redact::{redact_text, redact_url, redact_wecom_webhook, redact_yaml_value};
use rw_vision::PersonKind;
use serde_json::json;
use std::path::PathBuf;
use std::process::ExitCode;

const HELP: &str = "\
rw-core-cli — room-watch core 命令行（默认离线；仅 --send 联网）

用法:
  rw-core-cli [--config PATH] [--root DIR] <命令>

命令:
  config show [--json]              打印生效配置（含 ui 段；凭据已打码）
  config set <key>=<value>...       写入同目录 config.local.yaml（最小增量，不改主配置）
  event demo [--kind owner|known|stranger] [--hits N] [--prompt]
                                    写入一条示例事件并入 outbox（同事务）
  outbox list [--limit N]           列出 outbox 记录
  outbox drain --dry-run [--limit N] 列出到期项（不改状态、不发送）
  notify test [--channel NAME] [--text TEXT] [--send]
                                    预览将发送的消息；加 --send 才真正联网

通用参数:
  --config PATH   主配置路径（默认 config.yaml；同目录自动叠加 config.local.yaml）
  --root DIR      覆盖数据根（默认 = 配置文件所在目录）
  -h, --help      显示本帮助
";

struct Cli {
    config: PathBuf,
    root: Option<PathBuf>,
    cmd: Vec<String>,
}

fn parse_args(argv: &[String]) -> Result<Cli, String> {
    let mut config = PathBuf::from("config.yaml");
    let mut root: Option<PathBuf> = None;
    let mut cmd: Vec<String> = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--config" => {
                i += 1;
                let v = argv.get(i).ok_or("--config 缺少路径")?;
                config = PathBuf::from(v);
            }
            "--root" => {
                i += 1;
                let v = argv.get(i).ok_or("--root 缺少目录")?;
                root = Some(PathBuf::from(v));
            }
            "-h" | "--help" => {
                cmd.clear();
                cmd.push("help".into());
                return Ok(Cli { config, root, cmd });
            }
            other => cmd.push(other.to_string()),
        }
        i += 1;
    }
    Ok(Cli { config, root, cmd })
}

fn load(cli: &Cli) -> Result<AppConfig, String> {
    load_config_with_root(&cli.config, cli.root.as_deref())
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn cmd_config_show(cli: &Cli, args: &[String]) -> Result<(), String> {
    // T8B：合并原始文档级展示（defaults + 主配置 + config.local.yaml），保留 `ui` 等强类型之外的段
    // （AppConfig 强类型反序列化会丢弃未知段）；敏感叶子仍走 redact.rs 既有规则打码。
    let doc = rw_core::config::merged_effective_doc(&cli.config, cli.root.as_deref())?;
    let red = redact_yaml_value(&doc);
    if has_flag(args, "--json") {
        let j = serde_json::to_value(&red).map_err(|e| e.to_string())?;
        println!("{}", serde_json::to_string_pretty(&j).map_err(|e| e.to_string())?);
    } else {
        print!("{}", serde_yaml::to_string(&red).map_err(|e| e.to_string())?);
    }
    Ok(())
}


fn cmd_config_set(cli: &Cli, args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("用法: config set <key>=<value>（如 notify.wecom_bot.webhook=...）".into());
    }
    for kv in args {
        let (k, v) = kv.split_once('=').ok_or_else(|| format!("参数必须是 key=value：{kv}"))?;
        if k.trim().is_empty() {
            return Err("key 不能为空".into());
        }
        let local = set_local_value(&cli.config, k.trim(), v)?;
        // 只打印键名，不回显可能含凭据的值
        println!("已写入 {}: {}", local.display(), k.trim());
    }
    Ok(())
}

fn cmd_event_demo(cli: &Cli, args: &[String]) -> Result<(), String> {
    let cfg = load(cli)?;
    let kind = match flag_value(args, "--kind").as_deref().unwrap_or("stranger") {
        "owner" => PersonKind::Owner,
        "family" => PersonKind::Family,
        "guest" => PersonKind::Guest,
        "known" => PersonKind::Known,
        "stranger" => PersonKind::Stranger,
        other => return Err(format!("--kind 仅支持 owner|family|guest|known|stranger，收到 {other}")),
    };
    let hits: u32 = flag_value(args, "--hits").and_then(|v| v.parse().ok()).unwrap_or(1).max(1);
    let prompt = has_flag(args, "--prompt");
    let cluster = if kind == PersonKind::Stranger && (prompt || hits >= 3) {
        Some(rw_vision::ClusterUpdate {
            cluster_id: 1,
            person_id: 1,
            created: false,
            counted: true,
            hits,
            prompt: prompt || hits >= 3,
            score: 0.6,
        })
    } else {
        None
    };
    let ts = rw_core::now_ms();
    let out = compose_enter(&EnterSignal {
        ts_ms: ts,
        kind,
        name: if kind == PersonKind::Known { Some("已知访客") } else { None },
        cluster: cluster.as_ref(),
        hits,
        person_id: Some(1),
        snapshot_path: None,
        video_path: None,
    });
    let channel = effective_channels(&cfg.notify).into_iter().next().unwrap_or_else(|| "none".into());
    let db_path = PathBuf::from(&cfg.outbox.database);
    let ob = Outbox::open(&db_path, &cfg.outbox)?;
    let mut ev: EventRecord = out.event.clone();
    let payload = json!({"text": out.text, "severity": out.severity}).to_string();
    let (event_id, outbox_id) = ob.insert_event_and_enqueue(
        &mut ev,
        &channel,
        if out.suppressed { None } else { Some(out.dedup_key.as_str()) },
        &payload,
        ts,
    )?;
    if let Some(mut pev) = out.prompt_event.clone() {
        let store = rw_core::EventStore::new(ob.db().clone());
        store.insert_event(&mut pev)?;
        println!("prompt_event id={} kind={}", pev.id, pev.kind);
    }
    println!("event id={} kind={} label={} prompt={}", event_id, ev.kind, ev.label, ev.prompt);
    match outbox_id {
        Some(oid) => println!("outbox id={} channel={} status=pending", oid, channel),
        None => println!("outbox 未新增（dedup_key 重复或已抑制）"),
    }
    println!("text: {}", redact_text(&out.text, &cfg));
    Ok(())
}

fn cmd_outbox_list(cli: &Cli, args: &[String]) -> Result<(), String> {
    let cfg = load(cli)?;
    let limit: usize = flag_value(args, "--limit").and_then(|v| v.parse().ok()).unwrap_or(50);
    let ob = Outbox::open(&PathBuf::from(&cfg.outbox.database), &cfg.outbox)?;
    let items = ob.list_all(limit)?;
    if items.is_empty() {
        println!("（outbox 无记录）");
        return Ok(());
    }
    for it in items {
        let err = redact_text(&it.last_error, &cfg);
        println!(
            "#{} status={} channel={} attempts={} next_attempt_at={} dedup_key={} last_error={}",
            it.id,
            it.status.as_str(),
            it.channel,
            it.attempts,
            it.next_attempt_at,
            if it.dedup_key.is_empty() { "-" } else { it.dedup_key.as_str() },
            if err.is_empty() { "-" } else { err.as_str() }
        );
    }
    Ok(())
}

fn cmd_outbox_drain(cli: &Cli, args: &[String]) -> Result<(), String> {
    if !has_flag(args, "--dry-run") {
        return Err("P2a 的 outbox drain 仅支持 --dry-run；真实投递由 P2c agent worker 负责".into());
    }
    let cfg = load(cli)?;
    let limit: usize = flag_value(args, "--limit").and_then(|v| v.parse().ok()).unwrap_or(20);
    let ob = Outbox::open(&PathBuf::from(&cfg.outbox.database), &cfg.outbox)?;
    let now = rw_core::now_ms();
    let due = ob.due(now, limit)?;
    if due.is_empty() {
        println!("（无到期项）");
        return Ok(());
    }
    println!("--dry-run：将投递 {} 条（不发送、不改状态）", due.len());
    for it in due {
        let body = redact_text(&it.payload_json, &cfg);
        println!(
            "#{} channel={} attempts={} next_attempt_at={} payload={}",
            it.id, it.channel, it.attempts, it.next_attempt_at, body
        );
    }
    Ok(())
}

pub(crate) fn test_target_summary(channel: &str, cfg: &AppConfig) -> String {
    match channel.trim().to_ascii_lowercase().as_str() {
        "wecom_bot" => redact_url(&redact_wecom_webhook(&cfg.notify.wecom_bot.webhook)),
        "webhook" => redact_url(&cfg.notify.webhook.url),
        "wxpusher" => "https://wxpusher.zjiecode.com/api/send/message (appToken=***, uid=***)".to_string(),
        "serverchan" => "https://sctapi.ftqq.com/***.send".to_string(),
        _ => "(无网络目标)".to_string(),
    }
}

fn cmd_notify_test(cli: &Cli, args: &[String]) -> Result<(), String> {
    let cfg = load(cli)?;
    let channel_name = flag_value(args, "--channel").unwrap_or_else(|| cfg.notify.channel.clone());
    let text = flag_value(args, "--text").unwrap_or_else(|| "room-watch 通知测试".to_string());
    let send = has_flag(args, "--send");
    let target = test_target_summary(&channel_name, &cfg);
    println!("渠道: {}", channel_name);
    println!("目标: {}", redact_text(&target, &cfg));
    println!("内容: {}", redact_text(&text, &cfg));
    if !send {
        println!("（未联网；加 --send 才会真正发送）");
        return Ok(());
    }
    let transport = std::sync::Arc::new(UreqTransport::new());
    let ch = build_channel(&channel_name, &cfg.notify, transport)?;
    let msg = Message {
        text,
        owner: Some("owner".into()),
        ts_ms: rw_core::now_ms(),
        ..Message::default()
    };
    let res = ch.send(&msg);
    if res.ok {
        println!("发送成功");
        Ok(())
    } else {
        Err(format!("发送失败（retryable={}）: {}", res.retryable, redact_text(&res.error, &cfg)))
    }
}

fn run() -> Result<(), String> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let cli = parse_args(&argv)?;
    let Some(first) = cli.cmd.first() else {
        print!("{HELP}");
        return Ok(());
    };
    let rest = &cli.cmd[1..];
    match first.as_str() {
        "help" => {
            print!("{HELP}");
            Ok(())
        }
        "config" => match rest.first().map(|s| s.as_str()) {
            Some("show") => cmd_config_show(&cli, &rest[1..]),
            Some("set") => cmd_config_set(&cli, &rest[1..]),
            _ => Err("用法: config show [--json] | config set <key>=<value>".into()),
        },
        "event" => match rest.first().map(|s| s.as_str()) {
            Some("demo") => cmd_event_demo(&cli, &rest[1..]),
            _ => Err("用法: event demo [--kind ...] [--hits N] [--prompt]".into()),
        },
        "outbox" => match rest.first().map(|s| s.as_str()) {
            Some("list") => cmd_outbox_list(&cli, &rest[1..]),
            Some("drain") => cmd_outbox_drain(&cli, &rest[1..]),
            _ => Err("用法: outbox list [--limit N] | outbox drain --dry-run [--limit N]".into()),
        },
        "notify" => match rest.first().map(|s| s.as_str()) {
            Some("test") => cmd_notify_test(&cli, &rest[1..]),
            _ => Err("用法: notify test [--channel NAME] [--text TEXT] [--send]".into()),
        },
        other => Err(format!("未知命令: {other}（用 --help 查看用法）")),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("错误: {e}");
            ExitCode::from(2)
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t3s_test_target_summary_masks_webhook_query_and_userinfo() {
        let mut cfg = AppConfig::default();
        cfg.notify.webhook.url = "https://hookuser:HookPass123@hook.example.com/notify?token=HookToken456&foo=bar".into();
        let target = test_target_summary("webhook", &cfg);
        assert!(!target.contains("HookPass123") && !target.contains("HookToken456"), "{target}");
        assert!(target.contains("hookuser:***@") && target.contains("foo=bar"), "{target}");
        let shown = redact_text(&format!("目标: {target}"), &cfg);
        assert!(!shown.contains("HookPass123") && !shown.contains("HookToken456"), "{shown}");
    }
}
