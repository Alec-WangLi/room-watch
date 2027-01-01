use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rusqlite::{params, Connection};
use rw_app::people::*;
use rw_app::voice_rules::*;
use rw_app::{
    mark_person_impl, save_template_file, template_path, template_store_from_file,
    AppState, MarkPersonReq, TemplateEntry, TemplateFile,
};
use rw_core::load_config_with_root;
use rw_vision::{ClusterConfig, Embedding, PersonKind, StrangerIndex, EMBED_DIM};

fn temp_root(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("rw-b2a-{}-{}-{}", std::process::id(), tag, n));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn app_state(tag: &str, voice_extra_yaml: &str) -> AppState {
    let root = temp_root(tag);
    let cfg = format!("voice:\n  enabled: true\n  text: \"全局 {{name}}\"\n  volume: 0.35\n  cooldown_seconds: 50\n{voice_extra_yaml}");
    fs::write(root.join("config.yaml"), cfg).unwrap();
    fs::create_dir_all(root.join("data/captures")).unwrap();
    fs::create_dir_all(root.join("data/identity")).unwrap();
    let st = AppState::new(root);
    let tool_dir = st.root.join("tools");
    fs::create_dir_all(&tool_dir).unwrap();
    st.with_tool_dir(tool_dir)
}

fn emb(dim: usize) -> Embedding {
    let mut e = Embedding([0.0; EMBED_DIM]);
    e.0[dim] = 1.0;
    e
}

fn emb_blob(dim: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(EMBED_DIM * 4);
    for v in emb(dim).0.iter() {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn init_vision(st: &AppState) {
    let idx = StrangerIndex::open(
        &st.paths.vision_db(),
        ClusterConfig { cluster_threshold: 0.6, prompt_after_hits: 3, hit_dedup_ms: 1000 },
    )
    .unwrap();
    drop(idx);
}

fn insert_person_with_samples(
    _st: &AppState,
    conn: &Connection,
    kind: &str,
    name: Option<&str>,
    samples: &[(String, f32)],
    ts: i64,
) -> (i64, i64) {
    conn.execute("INSERT INTO persons(kind, name, created_at) VALUES(?1, ?2, ?3)", params![kind, name, ts]).unwrap();
    let pid = conn.last_insert_rowid();
    let c_blob = if samples.is_empty() { vec![0u8; EMBED_DIM * 4] } else { emb_blob(10) };
    conn.execute(
        "INSERT INTO clusters(person_id, centroid, best_face_path, best_quality, first_seen, last_seen, hits, last_hit_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?5)",
        params![pid, c_blob, samples.first().map(|s| s.0.clone()), samples.first().map(|s| s.1).unwrap_or(0.0), ts, ts + 500, samples.len() as i64],
    ).unwrap();
    let cid = conn.last_insert_rowid();
    for (i, (p, q)) in samples.iter().enumerate() {
        conn.execute(
            "INSERT INTO embeddings(person_id, cluster_id, vec, source, quality, face_path, created_at) VALUES(?1, ?2, ?3, 'agent', ?4, ?5, ?6)",
            params![pid, cid, emb_blob(10 + i as usize), q, p, ts + i as i64],
        ).unwrap();
    }
    (pid, cid)
}

fn make_sample(st: &AppState, name: &str) -> String {
    let p = st.paths.captures_dir().join(name);
    fs::write(&p, b"fake-jpg").unwrap();
    p.to_string_lossy().to_string()
}

fn init_outbox(st: &AppState) {
    let db = rw_core::Db::open(&st.paths.outbox_db()).unwrap();
    drop(db);
}

fn insert_event(st: &AppState, person_id: i64, cluster_id: i64, name: &str, snap: &str) -> i64 {
    let conn = Connection::open(st.paths.outbox_db()).unwrap();
    conn.execute(
        "INSERT INTO events(ts_ms, kind, label, person_id, cluster_id, name, snapshot_path) VALUES(1000, 'known_enter', 'known', ?1, ?2, ?3, ?4)",
        params![person_id, cluster_id, name, snap],
    ).unwrap();
    conn.last_insert_rowid()
}

fn tpl(name: &str, kind: &str, dim: usize, variant: &str) -> TemplateEntry {
    TemplateEntry { name: name.into(), kind: kind.into(), variant: variant.into(), emb: emb(dim).0.to_vec(), cluster_id: None, person_id: None, embedding_id: None }
}

#[test]
fn detail_dedups_samples_maps_event_and_legacy_schema_migrates() {
    // 老 schema（无 avatar_locked 列）直接可读详情与列表
    let legacy_root = temp_root("legacy_detail");
    fs::write(legacy_root.join("config.yaml"), "voice:\n  text: hi\n").unwrap();
    fs::create_dir_all(legacy_root.join("data/captures")).unwrap();
    fs::create_dir_all(legacy_root.join("var/db")).unwrap();
    {
        let c = Connection::open(legacy_root.join("var/db/vision.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE persons(id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, name TEXT, created_at INTEGER NOT NULL);
             CREATE TABLE clusters(id INTEGER PRIMARY KEY AUTOINCREMENT, person_id INTEGER NOT NULL, centroid BLOB NOT NULL, best_face_path TEXT, best_quality REAL NOT NULL DEFAULT 0, first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, hits INTEGER NOT NULL DEFAULT 0, last_hit_at INTEGER, prompted_at INTEGER);
             CREATE TABLE embeddings(id INTEGER PRIMARY KEY AUTOINCREMENT, person_id INTEGER NOT NULL, cluster_id INTEGER, vec BLOB NOT NULL, source TEXT, quality REAL NOT NULL DEFAULT 0, face_path TEXT, created_at INTEGER NOT NULL);
             INSERT INTO persons(id, kind, name, created_at) VALUES(7, 'stranger', NULL, 100);
             INSERT INTO clusters(id, person_id, centroid, best_face_path, best_quality, first_seen, last_seen, hits) VALUES(9, 7, X'00', 'data/captures/legacy.jpg', 0.5, 100, 200, 1);
             INSERT INTO embeddings(id, person_id, cluster_id, vec, source, quality, face_path, created_at) VALUES(1, 7, 9, X'00', 'agent', 0.5, 'data/captures/legacy.jpg', 100);",
        ).unwrap();
    }
    let legacy_st = AppState::new(legacy_root);
    let ld = get_person_detail_impl(&legacy_st, 7, 9).unwrap();
    assert!(!ld.avatar_locked);
    assert_eq!(ld.raw_name, None);
    assert_eq!(ld.kind_category, "stranger");
    assert_eq!(ld.sample_total, 1);
    assert_eq!(rw_app::list_people_impl(&legacy_st).people.len(), 1, "老库迁移后列表正常");
    let _ = fs::remove_dir_all(&legacy_st.root);

    let st = app_state("detail", "");
    init_vision(&st);
    let p1 = make_sample(&st, "Pic1.jpg");
    let p1_alt = p1.replace('\\', "/").to_uppercase();
    let p2 = make_sample(&st, "Pic2.jpg");
    let missing = st.paths.captures_dir().join("gone.jpg").to_string_lossy().to_string();
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pid, cid) = insert_person_with_samples(
        &st,
        &conn,
        "stranger",
        None,
        &[(p1_alt.clone(), 0.5), (p1.clone(), 0.8), (missing.clone(), 0.4)],
        1_735_000_000_000,
    );
    conn.execute("UPDATE clusters SET best_face_path=?1 WHERE id=?2", params![p1, cid]).unwrap();
    let (pid2, cid2) = insert_person_with_samples(&st, &conn, "stranger", None, &[(p2.clone(), 0.6)], 100);
    drop(conn);
    assert_ne!(pid, pid2);
    init_outbox(&st);
    let ev_id = insert_event(&st, pid, cid, "", &p1_alt);

    let d = get_person_detail_impl(&st, pid, cid).unwrap();
    assert_eq!(d.person_id, pid);
    assert_eq!(d.cluster_id, cid);
    assert_eq!(d.sample_total, 2, "大小写与斜杠差异归一后去重为 2 条（缺失文件也计入）");
    assert_eq!(d.samples.len(), 2);
    assert_eq!(d.samples[0].quality, 0.8, "同路径保留最高质量记录");
    assert!(d.samples[0].is_best_face);
    assert_eq!(d.samples[0].event_id, Some(ev_id));
    assert!(d.samples[1].event_id.is_none());
    assert_eq!(d.template_count, 0);
    assert!(d.template_kinds.is_empty());
    assert!(d.best_face_path.is_some());
    let j = serde_json::to_value(&d).unwrap();
    assert!(j.get("personId").is_some() && j.get("bestFacePath").is_some() && j.get("avatarLocked").is_some());
    assert!(j.get("person_id").is_none());
    assert!(j["samples"][0].get("isBestFace").is_some() && j["samples"][0].get("eventId").is_some());

    assert!(get_person_detail_impl(&st, pid, cid2).is_err(), "簇不属于该人拒绝");
    assert!(get_person_detail_impl(&st, pid, cid + 999).is_err());
}

#[test]
fn set_avatar_validates_membership_safe_media_and_lock() {
    let st = app_state("avatar", "");
    init_vision(&st);
    let a = make_sample(&st, "a.jpg");
    let b = make_sample(&st, "b.jpg");
    let other = make_sample(&st, "other.jpg");
    let ghost = st.paths.captures_dir().join("ghost.jpg").to_string_lossy().to_string();
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pid, cid) = insert_person_with_samples(&st, &conn, "stranger", None, &[(a, 0.5), (b.clone(), 0.7), (ghost, 0.9)], 1000);
    let (_opid, ocid) = insert_person_with_samples(&st, &conn, "stranger", None, &[(other.clone(), 0.6)], 2000);
    drop(conn);

    let d = set_person_avatar_impl(&st, pid, cid, &b, true).unwrap();
    assert!(d.avatar_locked);
    assert_eq!(d.best_face_path.as_deref(), Some(st.safe_media(&b).unwrap().as_str()));
    assert!(d.samples.iter().find(|s| s.is_best_face).is_some());

    assert!(set_person_avatar_impl(&st, pid, cid, &other, true).is_err(), "非本簇照片拒绝");
    assert!(set_person_avatar_impl(&st, pid, ocid, &b, true).is_err(), "非本簇拒绝");
    assert!(set_person_avatar_impl(&st, pid, cid, &st.paths.vision_db().to_string_lossy(), false).is_err(), "库文件非样本拒绝");
    assert!(set_person_avatar_impl(&st, pid, cid, &st.paths.captures_dir().join("ghost.jpg").to_string_lossy(), false).is_err(), "文件不存在拒绝");

    let d2 = set_person_avatar_impl(&st, pid, cid, &b, false).unwrap();
    assert!(!d2.avatar_locked, "解除锁定");
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn rename_updates_everywhere_and_rejects_duplicate_without_partial_changes() {
    let extra = "  rules:\n  - name: 张三\n    kind: known\n    text: 张三专属\n  - name: 李四\n    kind: owner\n    text: 李四专属\n";
    let st = app_state("rename", extra);
    init_vision(&st);
    let s1 = make_sample(&st, "r1.jpg");
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pid1, cid1) = insert_person_with_samples(&st, &conn, "known", Some("张三"), &[(s1.clone(), 0.8)], 1000);
    let (pid2, _cid2) = insert_person_with_samples(&st, &conn, "owner", Some("李四"), &[(s1.clone(), 0.7)], 2000);
    drop(conn);
    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let tpl_path = template_path(&st, &cfg);
    save_template_file(&tpl_path, &TemplateFile {
        templates: vec![tpl("张三", "known", 10, "v1"), tpl("张三", "known", 11, "v2"), tpl("李四", "owner", 12, "v3")],
    }).unwrap();
    init_outbox(&st);
    insert_event(&st, pid1, cid1, "张三", &s1);

    // 不同 kind（owner vs known）同名也拒绝
    let err = rename_person_impl(&st, pid1, "李四").unwrap_err();
    assert!(err.contains("合并人物"), "友好重名提示: {err}");
    assert!(rename_person_impl(&st, pid1, "   ").is_err());
    assert!(rename_person_impl(&st, pid1, "坏\n名字").is_err());

    let res = rename_person_impl(&st, pid1, "张三新").unwrap();
    assert_eq!(res.person_id, pid1);
    assert_eq!(res.name, "张三新");
    assert_eq!(res.updated_templates, 2);
    assert_eq!(res.updated_events, 1);
    assert_eq!(res.migrated_voice_rules, 1);

    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let n1: String = conn.query_row("SELECT name FROM persons WHERE id=?1", params![pid1], |r| r.get(0)).unwrap();
    assert_eq!(n1, "张三新");
    drop(conn);
    let oconn = Connection::open(st.paths.outbox_db()).unwrap();
    let ev_name: String = oconn.query_row("SELECT name FROM events WHERE person_id=?1", params![pid1], |r| r.get(0)).unwrap();
    assert_eq!(ev_name, "张三新");
    drop(oconn);
    let f = rw_app::load_template_file(&tpl_path).unwrap();
    assert_eq!(f.templates.iter().filter(|t| t.name == "张三新").count(), 2);
    assert_eq!(f.templates.iter().filter(|t| t.name == "李四").count(), 1);
    let cfg2 = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let raw_rules = raw_rules_from_app(&cfg2);
    assert!(raw_rules.iter().any(|r| r.get("name").and_then(|v| v.as_str()) == Some("张三新")));
    assert!(!raw_rules.iter().any(|r| r.get("name").and_then(|v| v.as_str()) == Some("张三")));
    assert_eq!(cfg2.voice.as_ref().unwrap().get("volume").and_then(|v| v.as_f64()), Some(0.35));

    // 第二次撞名失败后原数据不半改
    let before_tpl = fs::read(&tpl_path).unwrap();
    assert!(rename_person_impl(&st, pid1, "李四").is_err());
    let f2 = rw_app::load_template_file(&tpl_path).unwrap();
    assert_eq!(fs::read(&tpl_path).unwrap(), before_tpl);
    assert_eq!(f2.templates.iter().filter(|t| t.name == "张三新").count(), 2);
    let oconn = Connection::open(st.paths.outbox_db()).unwrap();
    let ev_name2: String = oconn.query_row("SELECT name FROM events WHERE person_id=?1", params![pid1], |r| r.get(0)).unwrap();
    assert_eq!(ev_name2, "张三新");
    assert!(rename_person_impl(&st, pid2, "李四").is_ok(), "改为自己当前名允许");
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn merge_updates_vision_templates_events_and_voice_rules() {
    let extra = "  rules:\n  - name: 源名\n    kind: known\n    text: 源规则\n  - name: 目标\n    kind: known\n    text: 目标规则\n";
    let st = app_state("merge", extra);
    init_vision(&st);
    let src1 = make_sample(&st, "src1.jpg");
    let src2 = make_sample(&st, "src2.jpg");
    let dst1 = make_sample(&st, "dst1.jpg");
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (spid, scid) = insert_person_with_samples(&st, &conn, "stranger", Some("源名"), &[(src1.clone(), 0.8), (src2.clone(), 0.7)], 1000);
    let (tpid, tcid) = insert_person_with_samples(&st, &conn, "known", Some("目标"), &[(dst1.clone(), 0.9)], 2000);
    // 源人物额外簇 1 条样本
    let extra_path = make_sample(&st, "src3.jpg");
    conn.execute("INSERT INTO clusters(person_id, centroid, best_face_path, best_quality, first_seen, last_seen, hits) VALUES(?1, ?2, ?3, 0.6, 900, 900, 1)", params![spid, emb_blob(30), extra_path]).unwrap();
    let scid2 = conn.last_insert_rowid();
    conn.execute("INSERT INTO embeddings(person_id, cluster_id, vec, source, quality, face_path, created_at) VALUES(?1, ?2, ?3, 'agent', 0.6, ?4, 900)", params![spid, scid2, emb_blob(31), extra_path]).unwrap();
    // 把部分 embedding 向量替换为模板向量，方便 best_match 验证
    let blobs = [emb_blob(60)];
    conn.execute("UPDATE embeddings SET vec=?1 WHERE id=(SELECT MIN(id) FROM embeddings WHERE cluster_id=?2)", params![blobs[0], scid], ).unwrap();
    drop(conn);
    assert_ne!(scid, scid2);

    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let tpl_path = template_path(&st, &cfg);
    save_template_file(&tpl_path, &TemplateFile {
        templates: vec![
            tpl("目标", "known", 50, "t0"),
            tpl("源名", "known", 50, "s_dup"),
            tpl("源名", "known", 60, "s1"),
            tpl("源名", "known", 61, "s2"),
            tpl("无关", "known", 70, "other"),
        ],
    }).unwrap();
    init_outbox(&st);
    insert_event(&st, spid, scid, "源名", &src1);
    insert_event(&st, spid, scid2, "源名", &src2);

    let res = merge_person_impl(&st, spid, scid, tpid, tcid).unwrap();
    assert_eq!(res.target_person_id, tpid);
    assert_eq!(res.target_cluster_id, tcid);
    assert_eq!(res.moved_embeddings, 3);
    assert_eq!(res.merged_templates, 3);
    assert_eq!(res.updated_events, 2);

    assert!(merge_person_impl(&st, tpid, tcid, tpid, tcid).is_err(), "源=目标拒绝");
    assert!(merge_person_impl(&st, 99999, scid, tpid, tcid).is_err());

    let vconn = Connection::open(st.paths.vision_db()).unwrap();
    let src_person_left: i64 = vconn.query_row("SELECT COUNT(*) FROM persons WHERE id=?1", params![spid], |r| r.get(0)).unwrap();
    assert_eq!(src_person_left, 0);
    let src_cl_left: i64 = vconn.query_row("SELECT COUNT(*) FROM clusters WHERE person_id=?1 OR id IN (?2, ?3)", params![spid, scid, scid2], |r| r.get(0)).unwrap();
    assert_eq!(src_cl_left, 0);
    let dst_count: i64 = vconn.query_row("SELECT COUNT(*) FROM embeddings WHERE cluster_id=?1", params![tcid], |r| r.get(0)).unwrap();
    assert_eq!(dst_count, 4, "目标原 1 + 迁入 3");
    drop(vconn);

    let oconn = Connection::open(st.paths.outbox_db()).unwrap();
    let moved_events: i64 = oconn.query_row("SELECT COUNT(*) FROM events WHERE person_id=?1 AND cluster_id=?2 AND name='目标'", params![tpid, tcid], |r| r.get(0)).unwrap();
    assert_eq!(moved_events, 2);
    drop(oconn);

    let f = rw_app::load_template_file(&tpl_path).unwrap();
    let target_tpls: Vec<_> = f.templates.iter().filter(|t| t.name == "目标").collect();
    assert_eq!(target_tpls.len(), 3, "源重复向量(50)被 cos≥0.95 去重，已有 50 与 60、61 保留");
    assert!(target_tpls.iter().all(|t| t.kind == "known"));
    assert_eq!(f.templates.iter().filter(|t| t.name == "无关").count(), 1);
    let store = template_store_from_file(&f).unwrap();
    let m = store.best_match(&emb(60)).unwrap();
    assert_eq!(m.0, "目标", "合并后源样本向量命中目标名");
    assert_eq!(m.1, PersonKind::Known);

    let cfg2 = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let raw = raw_rules_from_app(&cfg2);
    assert_eq!(raw.iter().filter(|r| r.get("name").and_then(|v| v.as_str()) == Some("目标")).count(), 1, "目标已有同 key 规则时不重复");
    assert_eq!(raw[0].get("text").and_then(|v| v.as_str()), Some("目标规则"), "目标原规则优先保留");
    assert!(!raw.iter().any(|r| r.get("name").and_then(|v| v.as_str()) == Some("源名")));

    // 模板 24 上限纯函数验证
    let many: Vec<TemplateEntry> = (0..30).map(|i| tpl("目标", "known", 100 + i, &format!("v{i}"))).collect();
    let capped = dedup_cap_target_templates(many, "目标");
    assert_eq!(capped.len(), 24);
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn merge_voice_rules_pure_inherits_when_target_missing() {
    let raw: Vec<serde_yaml::Value> = serde_yaml::from_str("- name: 源名\n  kind: known\n  text: 源文案\n").unwrap();
    let out = migrate_rules_for_merge(&raw, "源名", "目标", "known");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].get("name").and_then(|v| v.as_str()), Some("目标"));
    assert_eq!(out[0].get("text").and_then(|v| v.as_str()), Some("源文案"));
    assert_eq!(out[0].get("kind").and_then(|v| v.as_str()), Some("known"));

    // kind 参与去重：目标已有 known 同名规则时，guest 源规则以 family 目标 kind 迁移（key=family）不应被 known 误去重；family 目标已有 family 时才去重
    let raw_mix: Vec<serde_yaml::Value> = serde_yaml::from_str(
        "- name: 目标\n  kind: known\n  text: 目标熟人规则\n- name: 源名\n  kind: guest\n  text: 源访客规则\n- name: 源名\n  kind: guest\n  text: 源访客重复规则\n",
    )
    .unwrap();
    let out_fam = migrate_rules_for_merge(&raw_mix, "源名", "目标", "family");
    assert_eq!(out_fam.len(), 2, "目标只有 known 规则，family kind 迁移规则不被误去重，源内重复 family 被去重: {out_fam:?}");
    assert_eq!(out_fam[1].get("kind").and_then(|v| v.as_str()), Some("family"));
    assert_eq!(out_fam[1].get("text").and_then(|v| v.as_str()), Some("源访客规则"));
    let out_known = migrate_rules_for_merge(&raw_mix, "源名", "目标", "known");
    assert_eq!(out_known.len(), 1, "目标已有 known 规则时，迁移到 known 的源规则按 kind key 去重");

}

#[test]
fn voice_rule_upsert_remove_preserves_config_and_default_vs_effective_text() {
    let extra = "  rules:\n  - kind: known\n    text: 类别默认 {name}\n  - name: 张三\n    kind: known\n    text: 张三原\n    cooldown_seconds: 30\n";
    let st = app_state("vrule", extra);

    let v = save_person_voice_rule_impl(&st, Some("李四".into()), "known".into(), None, "李四专属 {name}".into(), Some(15), true, false).unwrap();
    assert!(v.is_override);
    assert_eq!(v.text, "李四专属 {name}");
    assert_eq!(v.cooldown_seconds, Some(15));
    assert!(v.enabled);
    assert_eq!(v.effective_text, "李四专属 李四");
    assert_eq!(v.default_text, "类别默认 李四", "defaultText 忽略本人显式规则但保留类别规则");

    // 覆盖更新同 selector 不追加重复条
    let v2 = save_person_voice_rule_impl(&st, Some("李四".into()), "known".into(), None, "".into(), None, false, false).unwrap();
    assert!(v2.is_override && !v2.enabled && v2.text.is_empty());

    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let raw = raw_rules_from_app(&cfg);
    assert_eq!(raw.iter().filter(|r| r.get("name").and_then(|v| v.as_str()) == Some("李四")).count(), 1);
    assert_eq!(cfg.voice.as_ref().unwrap().get("volume").and_then(|v| v.as_f64()), Some(0.35));
    assert_eq!(cfg.voice.as_ref().unwrap().get("text").and_then(|v| v.as_str()), Some("全局 {name}"));
    assert!(raw.iter().any(|r| r.get("kind").and_then(|v| v.as_str()) == Some("known") && r.get("text").and_then(|v| v.as_str()) == Some("类别默认 {name}")));
    assert!(raw.iter().any(|r| r.get("name").and_then(|v| v.as_str()) == Some("张三")));

    let v3 = save_person_voice_rule_impl(&st, Some("李四".into()), "known".into(), None, "".into(), None, true, true).unwrap();
    assert!(!v3.is_override);
    assert_eq!(v3.text, "");
    assert_eq!(v3.cooldown_seconds, None);
    assert_eq!(v3.effective_text, "类别默认 李四");
    assert_eq!(v3.default_text, "类别默认 李四");

    // 无名陌生人按 cluster_id
    let vc = save_person_voice_rule_impl(&st, None, "stranger".into(), Some(55), "簇 {cluster_id} 来了".replace("{cluster_id}", "{hits}").as_str().into(), Some(0), true, false).unwrap();
    assert!(vc.is_override);
    let g = get_person_voice_rule_impl(&st, None, "stranger".into(), Some(55)).unwrap();
    assert!(g.is_override);
    let raw2 = raw_rules_from_app(&load_config_with_root(&st.config_path, Some(&st.root)).unwrap());
    let crow = raw2.iter().find(|r| r.get("cluster_id").and_then(|v| v.as_i64()) == Some(55)).unwrap();
    assert_eq!(crow.get("kind").and_then(|v| v.as_str()), Some("stranger"));
    assert!(crow.get("name").map(|v| v.is_null()).unwrap_or(true));

    assert!(save_person_voice_rule_impl(&st, None, "stranger".into(), None, "x".into(), None, true, false).is_err());
    assert!(save_person_voice_rule_impl(&st, Some("李四".into()), "known".into(), None, "a".repeat(201), None, true, false).is_err());
    assert!(save_person_voice_rule_impl(&st, Some("李四".into()), "known".into(), None, "坏\n字".into(), None, true, false).is_err());
    assert!(save_person_voice_rule_impl(&st, Some("李四".into()), "known".into(), None, "ok".into(), Some(3601), true, false).is_err());
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn preview_voice_validates_and_builds_args_with_fake_runner() {
    let st = app_state("preview", "");
    fs::write(st.tool_dir.join("rw-aux-cli.exe"), b"dummy").unwrap();
    let seen: RefCell<Vec<(PathBuf, Vec<String>, Duration)>> = RefCell::new(Vec::new());
    let ok_runner = |exe: &Path, args: &[String], timeout: Duration| -> Result<rw_app::ToolOutput, String> {
        seen.borrow_mut().push((exe.to_path_buf(), args.to_vec(), timeout));
        Ok(rw_app::ToolOutput { code: 0, stdout: "{\"ok\":true}".into(), stderr: String::new() })
    };
    let msg = preview_voice_impl(&st, "你好，{name}", ok_runner).unwrap();
    assert!(!msg.is_empty());
    {
        let got = seen.borrow();
        assert_eq!(got.len(), 1);
        let (exe, args, timeout) = &got[0];
        assert!(exe.ends_with("rw-aux-cli.exe"));
        assert_eq!(args, &vec![
            "say".to_string(), "--text".to_string(), "你好，{name}".to_string(),
            "--root".to_string(), st.root.to_string_lossy().to_string(),
            "--json".to_string(), "--force".to_string(),
        ]);
        assert_eq!(*timeout, Duration::from_secs(30));
    }
    assert!(preview_voice_impl(&st, "", ok_runner).is_err());
    assert!(preview_voice_impl(&st, "x".repeat(201).as_str(), ok_runner).is_err());
    assert!(preview_voice_impl(&st, "a\nb", ok_runner).is_err());
    assert_eq!(seen.borrow().len(), 1, "非法文案不触发 runner");

    let fail = preview_voice_impl(&st, "你好", |_e, _a, _t| Ok(rw_app::ToolOutput { code: 1, stdout: String::new(), stderr: "TTS 错误".into() }));
    assert!(fail.unwrap_err().contains("TTS 错误"));
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn mark_person_migrates_cluster_voice_rule_to_named_rule() {
    let cid_placeholder = 0i64;
    let st = app_state("markrule", "rules: []\n");
    init_vision(&st);
    let s1 = make_sample(&st, "m1.jpg");
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pid, cid) = insert_person_with_samples(&st, &conn, "stranger", None, &[(s1, 0.8)], 1000);
    drop(conn);
    assert_ne!(cid, cid_placeholder);

    // 写入绑定该 cluster_id 的临时规则
    fs::write(
        &st.config_path,
        format!("voice:\n  enabled: true\n  rules:\n    - cluster_id: {cid}\n      kind: stranger\n      text: 簇语音\n    - kind: known\n      text: 类别保留\n"),
    ).unwrap();

    let res = mark_person_impl(&st, &MarkPersonReq {
        person_id: pid,
        cluster_id: cid,
        action: "name".into(),
        name: Some("王五".into()),
        kind: Some("known".into()),
        embedding_id: None,
    }).unwrap();
    assert!(res.ok);
    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let raw = raw_rules_from_app(&cfg);
    assert!(!raw.iter().any(|r| r.get("cluster_id").and_then(|v| v.as_i64()) == Some(cid)), "临时 cluster_id 规则已迁走");
    assert!(raw.iter().any(|r| r.get("name").and_then(|v| v.as_str()) == Some("王五") && r.get("kind").and_then(|v| v.as_str()) == Some("known") && r.get("text").and_then(|v| v.as_str()) == Some("簇语音")));
    assert!(raw.iter().any(|r| r.get("kind").and_then(|v| v.as_str()) == Some("known") && r.get("text").and_then(|v| v.as_str()) == Some("类别保留")));
    let _ = fs::remove_dir_all(&st.root);
}

fn insert_event_full(st: &AppState, person_id: Option<i64>, cluster_id: Option<i64>, name: Option<&str>, snap: &str) -> i64 {
    let conn = Connection::open(st.paths.outbox_db()).unwrap();
    conn.execute(
        "INSERT INTO events(ts_ms, kind, label, person_id, cluster_id, name, snapshot_path) VALUES(1000, 'known_enter', 'known', ?1, ?2, ?3, ?4)",
        params![person_id, cluster_id, name, snap],
    ).unwrap();
    conn.last_insert_rowid()
}

fn add_extra_cluster(st: &AppState, pid: i64, dim: usize, ts: i64) -> i64 {
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let blob = emb_blob(dim);
    conn.execute(
        "INSERT INTO clusters(person_id, centroid, best_face_path, best_quality, first_seen, last_seen, hits) VALUES(?1, ?2, NULL, 0.5, ?3, ?3, 1)",
        params![pid, blob, ts],
    ).unwrap();
    let cid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO embeddings(person_id, cluster_id, vec, source, quality, face_path, created_at) VALUES(?1, ?2, ?3, 'agent', 0.5, NULL, ?4)",
        params![pid, cid, blob, ts],
    ).unwrap();
    cid
}

#[test]
fn fix_merge_rejects_unnamed_or_blank_target_without_any_write() {
    let st = app_state("merge_unnamed_target", "  rules:\n  - kind: stranger\n    text: 类别规则\n");
    init_vision(&st);
    let p = make_sample(&st, "u.jpg");
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (spid, scid) = insert_person_with_samples(&st, &conn, "known", Some("源"), &[(p.clone(), 0.8)], 1000);
    let (tpid_null, tcid_null) = insert_person_with_samples(&st, &conn, "stranger", None, &[(p.clone(), 0.7)], 2000);
    let (tpid_ws, tcid_ws) = insert_person_with_samples(&st, &conn, "stranger", Some("   "), &[(p.clone(), 0.6)], 3000);
    drop(conn);

    save_person_voice_rule_impl(&st, Some("旁观者".into()), "known".into(), None, "别人规则".into(), Some(9), true, false).unwrap();
    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let tpl_path = template_path(&st, &cfg);
    save_template_file(&tpl_path, &TemplateFile { templates: vec![tpl("源", "known", 10, "a")] }).unwrap();
    init_outbox(&st);
    insert_event_full(&st, Some(spid), Some(scid), Some("源"), &p);

    let local_path = st.root.join("config.local.yaml");
    let tpl_before = fs::read(&tpl_path).unwrap();
    let local_before = fs::read(&local_path).unwrap();
    let vision_before = fs::read(st.paths.vision_db()).unwrap();
    let outbox_before = fs::read(st.paths.outbox_db()).unwrap();

    for (tp, tc) in [(tpid_null, tcid_null), (tpid_ws, tcid_ws)] {
        let err = merge_person_impl(&st, spid, scid, tp, tc).unwrap_err();
        assert_eq!(err, "目标人物尚未标记命名，请先对目标人物「标记身份」命名后再合并");
    }

    assert_eq!(fs::read(&tpl_path).unwrap(), tpl_before, "templates.json 完全未变");
    assert_eq!(fs::read(&local_path).unwrap(), local_before, "config.local.yaml 完全未变");
    assert_eq!(fs::read(st.paths.vision_db()).unwrap(), vision_before, "vision.db 完全未变");
    assert_eq!(fs::read(st.paths.outbox_db()).unwrap(), outbox_before, "outbox.db 完全未变");
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn fix_merge_cluster_rules_inherit_target_selector_when_target_has_none() {
    let extra = "  rules:\n  - kind: stranger\n    text: 类别规则\n  - cluster_id: CLUSTER_A\n    kind: stranger\n    text: 簇一文案\n    cooldown_seconds: 77\n  - cluster_id: CLUSTER_B\n    kind: stranger\n    text: 簇二文案\n  - name: 别人\n    kind: known\n    text: 别人规则\n";
    let st = app_state("cluster_rule_inherit", "");
    init_vision(&st);
    let p = make_sample(&st, "cr.jpg");
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (spid, scid) = insert_person_with_samples(&st, &conn, "stranger", None, &[(p.clone(), 0.8)], 1000);
    let (tpid, tcid) = insert_person_with_samples(&st, &conn, "known", Some("目标姐"), &[(p.clone(), 0.9)], 2000);
    drop(conn);
    let scid2 = add_extra_cluster(&st, spid, 33, 1500);
    let yaml = extra.replace("CLUSTER_A", &scid.to_string()).replace("CLUSTER_B", &scid2.to_string());
    let base_cfg = fs::read_to_string(&st.config_path).unwrap();
    fs::write(&st.config_path, format!("{base_cfg}{yaml}")).unwrap();

    merge_person_impl(&st, spid, scid, tpid, tcid).unwrap();
    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let raw = raw_rules_from_app(&cfg);
    assert!(!raw.iter().any(|r| {
        let c = r.get("cluster_id").and_then(|v| v.as_i64());
        c == Some(scid) || c == Some(scid2)
    }), "合并后不得残留指向已删源簇的 cluster_id 死规则: {raw:?}");
    let target_rules: Vec<_> = raw.iter().filter(|r| r.get("name").and_then(|v| v.as_str()) == Some("目标姐")).collect();
    assert_eq!(target_rules.len(), 1, "多个源 cluster 规则映射到同一目标 selector 只保留一条: {raw:?}");
    assert_eq!(target_rules[0].get("kind").and_then(|v| v.as_str()), Some("known"));
    assert!(target_rules[0].get("cluster_id").map(|v| v.is_null()).unwrap_or(true));
    assert_eq!(target_rules[0].get("text").and_then(|v| v.as_str()), Some("簇一文案"));
    assert_eq!(target_rules[0].get("cooldown_seconds").and_then(|v| v.as_u64()), Some(77));
    assert_eq!(raw.len(), 3, "目标迁移规则 + 类别规则 + 别人规则共 3 条");
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn fix_merge_cluster_rules_dedup_against_late_target_rule() {
    let extra = "  rules:\n  - kind: stranger\n    text: 类别规则\n  - cluster_id: CLUSTER_A\n    kind: stranger\n    text: 簇一文案\n  - cluster_id: CLUSTER_B\n    kind: stranger\n    text: 簇二文案\n  - name: 目标姐\n    kind: known\n    text: 目标原有文案\n    cooldown_seconds: 12\n";
    let st = app_state("cluster_rule_dedup", "");
    init_vision(&st);
    let p = make_sample(&st, "crd.jpg");
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (spid, scid) = insert_person_with_samples(&st, &conn, "stranger", None, &[(p.clone(), 0.8)], 1000);
    let (tpid, tcid) = insert_person_with_samples(&st, &conn, "known", Some("目标姐"), &[(p.clone(), 0.9)], 2000);
    drop(conn);
    let scid2 = add_extra_cluster(&st, spid, 34, 1500);
    let yaml = extra.replace("CLUSTER_A", &scid.to_string()).replace("CLUSTER_B", &scid2.to_string());
    let base_cfg = fs::read_to_string(&st.config_path).unwrap();
    fs::write(&st.config_path, format!("{base_cfg}{yaml}")).unwrap();

    merge_person_impl(&st, spid, scid, tpid, tcid).unwrap();
    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let raw = raw_rules_from_app(&cfg);
    assert!(!raw.iter().any(|r| {
        let c = r.get("cluster_id").and_then(|v| v.as_i64());
        c == Some(scid) || c == Some(scid2)
    }), "源 cluster_id 规则必须清理/去重: {raw:?}");
    let target_rules: Vec<_> = raw.iter().filter(|r| r.get("name").and_then(|v| v.as_str()) == Some("目标姐")).collect();
    assert_eq!(target_rules.len(), 1, "目标已有同 selector 规则（即使在数组末尾）时不重复");
    assert_eq!(target_rules[0].get("text").and_then(|v| v.as_str()), Some("目标原有文案"), "保留目标已有规则文案");
    assert_eq!(target_rules[0].get("cooldown_seconds").and_then(|v| v.as_u64()), Some(12));
    assert_eq!(raw.len(), 2, "只剩目标规则与类别规则");
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn fix_rename_updates_null_person_id_events_but_not_other_person() {
    let st = app_state("rename_null_pid_ev", "");
    init_vision(&st);
    let p = make_sample(&st, "rn.jpg");
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pid1, cid1) = insert_person_with_samples(&st, &conn, "known", Some("旧名"), &[(p.clone(), 0.8)], 1000);
    let (pid2, cid2) = insert_person_with_samples(&st, &conn, "known", Some("无关人"), &[(p.clone(), 0.7)], 2000);
    drop(conn);
    init_outbox(&st);
    let e1 = insert_event_full(&st, Some(pid1), Some(cid1), Some("旧名"), "cap1.jpg");
    let e2 = insert_event_full(&st, None, None, Some("旧名"), "cap2.jpg");
    let e3 = insert_event_full(&st, Some(pid2), Some(cid2), Some("旧名"), "cap3.jpg");
    let e4 = insert_event_full(&st, None, None, Some("别的东西"), "cap4.jpg");

    let res = rename_person_impl(&st, pid1, "新名").unwrap();
    assert_eq!(res.updated_events, 2, "person_id 匹配 1 条 + person_id NULL 且同名 1 条");

    let oconn = Connection::open(st.paths.outbox_db()).unwrap();
    let row = |id: i64| -> (Option<i64>, Option<String>) {
        oconn.query_row("SELECT person_id, name FROM events WHERE id=?1", params![id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    };
    assert_eq!(row(e1), (Some(pid1), Some("新名".into())));
    assert_eq!(row(e2), (None, Some("新名".into())), "person_id NULL 但 name 为旧名的历史事件同步改名");
    assert_eq!(row(e3), (Some(pid2), Some("旧名".into())), "同名但属于另一有效 person_id 的事件不能被误改");
    assert_eq!(row(e4), (None, Some("别的东西".into())));
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn fix_merge_updates_events_by_cluster_ids_and_null_pid_name() {
    let st = app_state("merge_ev_all", "");
    init_vision(&st);
    let p = make_sample(&st, "me.jpg");
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (spid, scid) = insert_person_with_samples(&st, &conn, "stranger", Some("源名"), &[(p.clone(), 0.8)], 1000);
    let (tpid, tcid) = insert_person_with_samples(&st, &conn, "known", Some("目标名"), &[(p.clone(), 0.9)], 2000);
    let (opid, ocid) = insert_person_with_samples(&st, &conn, "known", Some("别人"), &[(p.clone(), 0.6)], 3000);
    drop(conn);
    let scid2 = add_extra_cluster(&st, spid, 44, 1500);
    init_outbox(&st);

    let ev1 = insert_event_full(&st, Some(spid), Some(scid), Some("源名"), "s1.jpg");
    let ev2 = insert_event_full(&st, None, Some(scid2), None, "s2.jpg");
    let ev3 = insert_event_full(&st, None, None, Some("源名"), "s3.jpg");
    let ev4 = insert_event_full(&st, Some(opid), Some(ocid), Some("源名"), "s4.jpg");
    let ev5 = insert_event_full(&st, None, None, Some("路人"), "s5.jpg");

    let res = merge_person_impl(&st, spid, scid, tpid, tcid).unwrap();
    assert_eq!(res.updated_events, 3, "按行去重累计：ev1/ev2/ev3 共 3 行（ev1 不重复计数）: {res:?}");

    let oconn = Connection::open(st.paths.outbox_db()).unwrap();
    let row = |id: i64| -> (Option<i64>, Option<i64>, Option<String>) {
        oconn.query_row("SELECT person_id, cluster_id, name FROM events WHERE id=?1", params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
    };
    let expect_dst = (Some(tpid), Some(tcid), Some("目标名".to_string()));
    assert_eq!(row(ev1), expect_dst);
    assert_eq!(row(ev2), expect_dst, "person_id NULL 但 cluster_id 属于源簇的事件归入目标");
    assert_eq!(row(ev3), expect_dst, "person_id/cluster_id NULL 但 name 为源名的事件归入目标");
    assert_eq!(row(ev4), (Some(opid), Some(ocid), Some("源名".into())), "另一有效 person_id 的同名事件不被误改");
    assert_eq!(row(ev5), (None, None, Some("路人".into())));

    let left_old_name: i64 = oconn.query_row(
        "SELECT COUNT(*) FROM events WHERE name='源名' AND (person_id IS NULL OR person_id=?1)",
        params![tpid], |r| r.get(0),
    ).unwrap();
    assert_eq!(left_old_name, 0, "归目标名下无旧源名残留");
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn fix_merge_templates_target_existing_first_before_source_for_cap24() {
    let st = app_state("merge_tpl_order", "");
    init_vision(&st);
    let p = make_sample(&st, "to.jpg");
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (spid, scid) = insert_person_with_samples(&st, &conn, "stranger", Some("源模板人"), &[(p.clone(), 0.8)], 1000);
    let (tpid, tcid) = insert_person_with_samples(&st, &conn, "known", Some("目标模板人"), &[(p.clone(), 0.9)], 2000);
    drop(conn);

    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let tpl_path = template_path(&st, &cfg);
    let mut templates = vec![tpl("无关", "known", 99, "other")];
    for i in 0..30 {
        templates.push(tpl("源模板人", "known", 100 + i, &format!("s{i}")));
    }
    for i in 0..24 {
        templates.push(tpl("目标模板人", "known", 300 + i, &format!("t{i}")));
    }
    save_template_file(&tpl_path, &TemplateFile { templates }).unwrap();

    merge_person_impl(&st, spid, scid, tpid, tcid).unwrap();
    let saved = rw_app::load_template_file(&tpl_path).unwrap();
    let target_tpls: Vec<_> = saved.templates.iter().filter(|t| t.name == "目标模板人").collect();
    assert_eq!(target_tpls.len(), 24, "目标模板仍封顶 24");
    for d in 300..324 {
        assert!(target_tpls.iter().any(|t| t.emb.get(d).copied().unwrap_or(0.0) > 0.99), "目标原有模板向量 dim={d} 必须优先保留，不被源模板挤掉");
    }
    assert_eq!(saved.templates.iter().filter(|t| t.name == "无关").count(), 1);
    let _ = fs::remove_dir_all(&st.root);
}
