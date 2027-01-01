//! 通知策略：把一次识别结果（`rw_vision::Decision` / `PersonKind` + `ClusterUpdate`）
//! 转成消息文本与事件。文本模板集中在 `templates`，单测覆盖四种情景。
use crate::event::EventRecord;
use rw_vision::{ClusterUpdate, Decision, PersonKind};
use serde_json::json;

pub mod templates {
    pub const OWNER: &str = "本人进入房间";
    pub const KNOWN: &str = "{name}进入房间";
    pub const KNOWN_FALLBACK: &str = "已知人物进入房间";
    pub const FAMILY: &str = "{name}（家人）进入房间";
    pub const FAMILY_FALLBACK: &str = "家人进入房间";
    pub const GUEST: &str = "{name}（访客）进入房间";
    pub const GUEST_FALLBACK: &str = "访客进入房间";
    pub const STRANGER: &str = "陌生人进入房间（第 {hits} 次出现）";
    pub const STRANGER_PROMPT: &str = "这个陌生人已出现 {hits} 次，是否标记身份？";
    pub const BLOCKED: &str = "已拉黑人员进入房间";
    pub const IGNORED: &str = "已忽略人物进入房间";
}

/// 识别判定 → 人物类别（`Decision::Match` 需要调用方给出命中的 `PersonKind`）。
///
/// 安全约束：低置信相似度落入 `[low, high)` 区间时判定为 `Decision::Uncertain`，
/// 不得继承本人（Owner）、拉黑（Blocked）、忽略（Ignored）或熟人（Known）等模板类别，
/// 一律返回 `PersonKind::Stranger`，交由陌生人聚类、录像与通知策略处理。
pub fn resolve_kind(decision: Decision, matched: Option<PersonKind>) -> PersonKind {
    match decision {
        Decision::Match => matched.unwrap_or(PersonKind::Owner),
        Decision::Stranger => PersonKind::Stranger,
        Decision::Uncertain => PersonKind::Stranger,
    }
}

#[derive(Debug, Clone)]
pub struct EnterSignal<'a> {
    pub ts_ms: i64,
    pub kind: PersonKind,
    pub name: Option<&'a str>,
    /// 本次命中的簇更新（陌生人场景）；`prompt=true` 表示同簇第 3 次出现。
    pub cluster: Option<&'a ClusterUpdate>,
    pub hits: u32,
    pub person_id: Option<i64>,
    pub snapshot_path: Option<&'a str>,
    pub video_path: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct PolicyOutput {
    pub text: String,
    pub severity: String,
    /// outbox 去重键（prompt 事件按 cluster 幂等）
    pub dedup_key: String,
    /// 主事件（进入事件；prompt 时 `prompt=true`）
    pub event: EventRecord,
    /// 需额外落库的「身份标记提醒」事件（仅 prompt 时 Some，kind=stranger_mark_prompt）
    pub prompt_event: Option<EventRecord>,
    /// ignored → 不推送（只落事件）
    pub suppressed: bool,
}

fn base_event(ts_ms: i64, kind: &str, label: &str, sig: &EnterSignal<'_>, hits: u32) -> EventRecord {
    let mut ev = EventRecord::new(ts_ms, kind, label);
    ev.person_id = sig.person_id;
    ev.cluster_id = sig.cluster.map(|c| c.cluster_id);
    ev.name = sig.name.map(|s| s.to_string());
    ev.hits = hits;
    ev.snapshot_path = sig.snapshot_path.map(|s| s.to_string());
    ev.video_path = sig.video_path.map(|s| s.to_string());
    ev
}

/// 核心策略：owner / known / stranger / stranger+第 3 次提醒 / blocked / ignored。
pub fn compose_enter(sig: &EnterSignal<'_>) -> PolicyOutput {
    let label = match sig.kind {
        PersonKind::Owner => "owner",
        PersonKind::Known => "known",
        PersonKind::Family => "family",
        PersonKind::Guest => "guest",
        PersonKind::Stranger => "stranger",
        PersonKind::Blocked => "blocked",
        PersonKind::Ignored => "ignored",
    };
    match sig.kind {
        PersonKind::Owner => {
            let text = templates::OWNER.to_string();
            let mut ev = base_event(sig.ts_ms, "owner_enter", label, sig, sig.hits);
            ev.meta_json = "{}".into();
            PolicyOutput {
                text,
                severity: "event".into(),
                dedup_key: format!("owner_enter:{}", sig.ts_ms),
                event: ev,
                prompt_event: None,
                suppressed: false,
            }
        }
        PersonKind::Known => {
            let name = sig.name.map(|s| s.trim()).filter(|s| !s.is_empty());
            let text = match name {
                Some(n) => templates::KNOWN.replace("{name}", n),
                None => templates::KNOWN_FALLBACK.to_string(),
            };
            let mut ev = base_event(sig.ts_ms, "known_enter", label, sig, sig.hits);
            ev.name = name.map(|s| s.to_string());
            PolicyOutput {
                text,
                severity: "event".into(),
                dedup_key: format!("known_enter:{}", sig.ts_ms),
                event: ev,
                prompt_event: None,
                suppressed: false,
            }
        }
        PersonKind::Family => {
            let name = sig.name.map(|s| s.trim()).filter(|s| !s.is_empty());
            let text = match name {
                Some(n) => templates::FAMILY.replace("{name}", n),
                None => templates::FAMILY_FALLBACK.to_string(),
            };
            let mut ev = base_event(sig.ts_ms, "family_enter", label, sig, sig.hits);
            ev.name = name.map(|s| s.to_string());
            PolicyOutput {
                text,
                severity: "event".into(),
                dedup_key: format!("family_enter:{}", sig.ts_ms),
                event: ev,
                prompt_event: None,
                suppressed: true,
            }
        }
        PersonKind::Guest => {
            let name = sig.name.map(|s| s.trim()).filter(|s| !s.is_empty());
            let text = match name {
                Some(n) => templates::GUEST.replace("{name}", n),
                None => templates::GUEST_FALLBACK.to_string(),
            };
            let mut ev = base_event(sig.ts_ms, "guest_enter", label, sig, sig.hits);
            ev.name = name.map(|s| s.to_string());
            PolicyOutput {
                text,
                severity: "event".into(),
                dedup_key: format!("guest_enter:{}", sig.ts_ms),
                event: ev,
                prompt_event: None,
                suppressed: false,
            }
        }
        PersonKind::Stranger => {
            let hits = sig
                .cluster
                .map(|c| c.hits)
                .filter(|h| *h > 0)
                .unwrap_or(sig.hits)
                .max(1);
            let mut text = templates::STRANGER.replace("{hits}", &hits.to_string());
            let prompt = sig.cluster.map(|c| c.prompt).unwrap_or(false);
            let mut ev = base_event(sig.ts_ms, "stranger_enter", label, sig, hits);
            let mut prompt_event = None;
            if prompt {
                let question = templates::STRANGER_PROMPT.replace("{hits}", &hits.to_string());
                text.push('\n');
                text.push_str(&question);
                ev.prompt = true;
                ev.meta_json = json!({ "prompt_text": question, "cluster_id": ev.cluster_id }).to_string();
                let mut pev = base_event(sig.ts_ms, "stranger_mark_prompt", label, sig, hits);
                pev.prompt = true;
                pev.meta_json = ev.meta_json.clone();
                prompt_event = Some(pev);
            }
            let dedup_key = if prompt {
                format!("stranger_mark_prompt:{}", sig.cluster.map(|c| c.cluster_id).unwrap_or(-1))
            } else {
                format!("stranger_enter:{}", sig.ts_ms)
            };
            PolicyOutput {
                text,
                severity: "event".into(),
                dedup_key,
                event: ev,
                prompt_event,
                suppressed: false,
            }
        }
        PersonKind::Blocked => {
            let mut ev = base_event(sig.ts_ms, "blocked_enter", label, sig, sig.hits);
            ev.meta_json = "{}".into();
            PolicyOutput {
                text: templates::BLOCKED.to_string(),
                severity: "critical".into(),
                dedup_key: format!("blocked_enter:{}", sig.ts_ms),
                event: ev,
                prompt_event: None,
                suppressed: false,
            }
        }
        PersonKind::Ignored => {
            let mut ev = base_event(sig.ts_ms, "ignored_enter", label, sig, sig.hits);
            ev.meta_json = "{}".into();
            PolicyOutput {
                text: templates::IGNORED.to_string(),
                severity: "event".into(),
                dedup_key: format!("ignored_enter:{}", sig.ts_ms),
                event: ev,
                prompt_event: None,
                suppressed: true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cluster(hits: u32, prompt: bool) -> ClusterUpdate {
        ClusterUpdate {
            cluster_id: 42,
            person_id: 42,
            created: false,
            counted: true,
            hits,
            prompt,
            score: 0.6,
        }
    }

    #[test]
    fn policy_owner_and_known_templates() {
        let owner = compose_enter(&EnterSignal {
            ts_ms: 1_000,
            kind: PersonKind::Owner,
            name: None,
            cluster: None,
            hits: 1,
            person_id: Some(1),
            snapshot_path: Some("data/captures/a.jpg"),
            video_path: None,
        });
        assert_eq!(owner.text, "本人进入房间");
        assert_eq!(owner.event.kind, "owner_enter");
        assert_eq!(owner.event.label, "owner");
        assert_eq!(owner.event.snapshot_path.as_deref(), Some("data/captures/a.jpg"));
        assert!(!owner.suppressed);
        assert!(owner.prompt_event.is_none());

        let known = compose_enter(&EnterSignal {
            ts_ms: 2_000,
            kind: PersonKind::Known,
            name: Some("张三"),
            cluster: None,
            hits: 4,
            person_id: Some(7),
            snapshot_path: None,
            video_path: None,
        });
        assert_eq!(known.text, "张三进入房间");
        assert_eq!(known.event.kind, "known_enter");
        assert_eq!(known.event.name.as_deref(), Some("张三"));
        assert_eq!(known.event.label, "known");

        let known_noname = compose_enter(&EnterSignal {
            ts_ms: 2_500,
            kind: PersonKind::Known,
            name: None,
            cluster: None,
            hits: 1,
            person_id: None,
            snapshot_path: None,
            video_path: None,
        });
        assert_eq!(known_noname.text, "已知人物进入房间");
    }

    #[test]
    fn policy_stranger_counts_and_third_hit_prompt() {
        let first = cluster(1, false);
        let out = compose_enter(&EnterSignal {
            ts_ms: 3_000,
            kind: PersonKind::Stranger,
            name: None,
            cluster: Some(&first),
            hits: 1,
            person_id: Some(42),
            snapshot_path: None,
            video_path: None,
        });
        assert_eq!(out.text, "陌生人进入房间（第 1 次出现）");
        assert_eq!(out.event.kind, "stranger_enter");
        assert_eq!(out.event.label, "stranger");
        assert_eq!(out.event.hits, 1);
        assert!(!out.event.prompt);
        assert!(out.prompt_event.is_none());
        assert_eq!(out.dedup_key, "stranger_enter:3000");

        // 第 3 次：追加问句 + prompt 事件（同簇幂等 dedup key）
        let third = cluster(3, true);
        let out3 = compose_enter(&EnterSignal {
            ts_ms: 4_000,
            kind: PersonKind::Stranger,
            name: None,
            cluster: Some(&third),
            hits: 3,
            person_id: Some(42),
            snapshot_path: Some("data/captures/b.jpg"),
            video_path: Some("data/captures/b.mp4"),
        });
        assert!(out3.text.starts_with("陌生人进入房间（第 3 次出现）\n"), "{}", out3.text);
        assert!(
            out3.text.contains("这个陌生人已出现 3 次，是否标记身份？"),
            "缺少提醒问句: {}",
            out3.text
        );
        assert_eq!(out3.event.kind, "stranger_enter");
        assert!(out3.event.prompt);
        let pev = out3.prompt_event.as_ref().expect("应另记 prompt 事件");
        assert_eq!(pev.kind, "stranger_mark_prompt");
        assert!(pev.prompt);
        assert_eq!(pev.cluster_id, Some(42));
        assert_eq!(pev.hits, 3);
        assert_eq!(out3.dedup_key, "stranger_mark_prompt:42");
        // 只出现 2 次不会提示
        let second = cluster(2, false);
        let out2 = compose_enter(&EnterSignal {
            ts_ms: 3_500,
            kind: PersonKind::Stranger,
            name: None,
            cluster: Some(&second),
            hits: 2,
            person_id: Some(42),
            snapshot_path: None,
            video_path: None,
        });
        assert_eq!(out2.text, "陌生人进入房间（第 2 次出现）");
        assert!(out2.prompt_event.is_none());
    }

    #[test]
    fn policy_blocked_ignored_and_resolve_kind() {
        let blocked = compose_enter(&EnterSignal {
            ts_ms: 5_000,
            kind: PersonKind::Blocked,
            name: None,
            cluster: None,
            hits: 1,
            person_id: Some(9),
            snapshot_path: None,
            video_path: None,
        });
        assert_eq!(blocked.severity, "critical");
        assert_eq!(blocked.event.kind, "blocked_enter");

        let ignored = compose_enter(&EnterSignal {
            ts_ms: 6_000,
            kind: PersonKind::Ignored,
            name: None,
            cluster: None,
            hits: 1,
            person_id: Some(10),
            snapshot_path: None,
            video_path: None,
        });
        assert!(ignored.suppressed);

        assert_eq!(resolve_kind(Decision::Match, Some(PersonKind::Known)), PersonKind::Known);
        assert_eq!(resolve_kind(Decision::Match, None), PersonKind::Owner);
        assert_eq!(resolve_kind(Decision::Stranger, Some(PersonKind::Known)), PersonKind::Stranger);
        assert_eq!(resolve_kind(Decision::Uncertain, None), PersonKind::Stranger);
    }

    #[test]
    fn policy_uncertain_never_inherits_template_kind() {
        // 低置信分数落入 [low, high) 时不得继承本人/熟人/拉黑/忽略等模板类别
        for tkind in [
            PersonKind::Owner,
            PersonKind::Known,
            PersonKind::Blocked,
            PersonKind::Ignored,
            PersonKind::Stranger,
        ] {
            assert_eq!(
                resolve_kind(Decision::Uncertain, Some(tkind)),
                PersonKind::Stranger,
                "Uncertain 不得继承模板类别 {tkind:?}"
            );
        }
        assert_eq!(resolve_kind(Decision::Uncertain, None), PersonKind::Stranger);
        // Match 与 Stranger 既有契约保持
        assert_eq!(resolve_kind(Decision::Match, Some(PersonKind::Owner)), PersonKind::Owner);
        assert_eq!(resolve_kind(Decision::Match, Some(PersonKind::Known)), PersonKind::Known);
        assert_eq!(resolve_kind(Decision::Match, None), PersonKind::Owner);
        assert_eq!(resolve_kind(Decision::Stranger, Some(PersonKind::Owner)), PersonKind::Stranger);
    }

    #[test]
    fn t4_policy_family_guest_matrix_and_uncertain_stranger() {
        for (kind, exp_kind, exp_label, exp_supp, prefix) in [
            (PersonKind::Family, "family_enter", "family", true, "family_enter:"),
            (PersonKind::Guest, "guest_enter", "guest", false, "guest_enter:"),
        ] {
            for (name, exp_text, exp_ev_name) in [
                (Some(" 妈妈 "), if kind == PersonKind::Family { "妈妈（家人）进入房间" } else { "妈妈（访客）进入房间" }, Some("妈妈")),
                (None, if kind == PersonKind::Family { "家人进入房间" } else { "访客进入房间" }, None),
                (Some("   "), if kind == PersonKind::Family { "家人进入房间" } else { "访客进入房间" }, None),
            ] {
                let out = compose_enter(&EnterSignal {
                    ts_ms: 12_345, kind, name, cluster: None, hits: 2, person_id: Some(7),
                    snapshot_path: Some("a.jpg"), video_path: None,
                });
                assert_eq!(out.event.kind, exp_kind);
                assert_eq!(out.event.label, exp_label);
                assert_eq!(out.severity, "event");
                assert_eq!(out.suppressed, exp_supp);
                assert_eq!(out.dedup_key, format!("{prefix}12345"));
                assert_eq!(out.text, exp_text);
                assert_eq!(out.event.name.as_deref(), exp_ev_name);
                assert!(out.prompt_event.is_none());
            }
        }
        assert_eq!(resolve_kind(Decision::Uncertain, Some(PersonKind::Family)), PersonKind::Stranger);
        assert_eq!(resolve_kind(Decision::Uncertain, Some(PersonKind::Guest)), PersonKind::Stranger);
        assert_eq!(resolve_kind(Decision::Uncertain, Some(PersonKind::Owner)), PersonKind::Stranger);
        assert_eq!(resolve_kind(Decision::Match, Some(PersonKind::Family)), PersonKind::Family);
        assert_eq!(resolve_kind(Decision::Match, Some(PersonKind::Guest)), PersonKind::Guest);
    }
}
