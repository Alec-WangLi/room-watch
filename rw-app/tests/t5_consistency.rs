use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::{params, Connection};
use rw_app::people::merge_person_impl;
use rw_app::{
    load_template_file, mark_person_impl, template_path, template_store_from_file,
    AppState, MarkPersonReq, TemplateFile,
};
use rw_core::load_config_with_root;
use rw_vision::{ClusterConfig, Embedding, PersonKind, StrangerIndex, EMBED_DIM};

fn temp_root(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("rw-t5-{}-{}-{}", std::process::id(), tag, n));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn app_state(tag: &str) -> AppState {
    let root = temp_root(tag);
    fs::write(
        root.join("config.yaml"),
        "vision:/n  thresholds:/n    cluster: 0.5\nvoice:/n  enabled: false\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("data/identity")).unwrap();
    fs::create_dir_all(root.join("data/captures")).unwrap();
    AppState::new(root)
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
        ClusterConfig { cluster_threshold: 0.5, prompt_after_hits: 3, hit_dedup_ms: 1000 },
    )
    .unwrap();
    drop(idx);
}

/// 在独立 person + 单 cluster 下插入多组指定维度的向量（不开 cos 0.5 合并），返回 (pid, cid, emb_ids)。
fn insert_person_dims(
    _st: &AppState,
    conn: &Connection,
    kind: &str,
    name: Option<&str>,
    dims: &[usize],
    ts: i64,
) -> (i64, i64, Vec<i64>) {
    conn.execute("INSERT INTO persons(kind, name, created_at) VALUES(?1, ?2, ?3)", params![kind, name, ts]).unwrap();
    let pid = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO clusters(person_id, centroid, best_face_path, best_quality, first_seen, last_seen, hits, last_hit_at)
         VALUES(?1, ?2, NULL, 0.8, ?3, ?4, ?5, ?3)",
        params![pid, emb_blob(dims[0]), ts, ts + 100, dims.len() as i64],
    )
    .unwrap();
    let cid = conn.last_insert_rowid();
    let mut ids = Vec::new();
    for (i, d) in dims.iter().enumerate() {
        conn.execute(
            "INSERT INTO embeddings(person_id, cluster_id, vec, source, quality, face_path, created_at)
             VALUES(?1, ?2, ?3, 'agent', 0.8, NULL, ?4)",
            params![pid, cid, emb_blob(*d), ts + i as i64],
        )
        .unwrap();
        ids.push(conn.last_insert_rowid());
    }
    (pid, cid, ids)
}

fn mark_req(person_id: i64, cluster_id: i64, action: &str, name: Option<&str>, kind: Option<&str>) -> MarkPersonReq {
    MarkPersonReq {
        person_id,
        cluster_id,
        action: action.to_string(),
        name: name.map(str::to_string),
        kind: kind.map(str::to_string),
        embedding_id: None,
    }
}

fn cos_sim(a: &[f32], b: &[f32]) -> f32 {
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..a.len().min(b.len()) {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na <= 0.0 || nb <= 0.0 { 0.0 } else { dot / (na * nb).sqrt() }
}

fn person_row(conn: &Connection, pid: i64) -> (String, Option<String>) {
    conn.query_row("SELECT kind, name FROM persons WHERE id=?1", params![pid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
}

#[test]
fn t5_relabel_removes_old_name_and_kind_templates() {
    let st = app_state("relabel_diff_name");
    init_vision(&st);
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pid, cid, _) = insert_person_dims(&st, &conn, "stranger", None, &[10, 11], 1000);
    drop(conn);

    let r1 = mark_person_impl(&st, &mark_req(pid, cid, "name", Some("张三"), Some("family"))).unwrap();
    assert!(r1.templates_added > 0);
    let tpl_path = template_path(&st, &load_config_with_root(&st.config_path, Some(&st.root)).unwrap());
    let f1 = load_template_file(&tpl_path).unwrap();
    let s1 = template_store_from_file(&f1).unwrap();
    assert_eq!(s1.best_match(&emb(10)).map(|m| (m.0, m.1)), Some(("张三".to_string(), PersonKind::Family)));

    let r2 = mark_person_impl(&st, &mark_req(pid, cid, "name", Some("李四"), Some("guest"))).unwrap();
    assert!(r2.ok);
    let f2 = load_template_file(&tpl_path).unwrap();
    assert!(!f2.templates.iter().any(|t| t.name == "张三"), "改标后不得残留旧名张三模板: {:?}", f2.templates.iter().map(|t| (&t.name, &t.kind)).collect::<Vec<_>>());
    assert!(!f2.templates.iter().any(|t| t.kind == "family"), "改标为 guest 后不得残留 family kind 模板");
    assert!(f2.templates.iter().all(|t| t.name == "李四" && t.kind == "guest"));
    let s2 = template_store_from_file(&f2).unwrap();
    let m = s2.best_match(&emb(10)).unwrap();
    assert_eq!((m.0.as_str(), m.1), ("李四", PersonKind::Guest));
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn t5_relabel_same_name_kind_change_and_enhance_dedup() {
    let st = app_state("relabel_same_name");
    init_vision(&st);
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pid, cid, _) = insert_person_dims(&st, &conn, "stranger", None, &[20, 21], 1000);
    drop(conn);

    mark_person_impl(&st, &mark_req(pid, cid, "name", Some("张三"), Some("family"))).unwrap();
    mark_person_impl(&st, &mark_req(pid, cid, "name", Some("张三"), Some("guest"))).unwrap();
    let tpl_path = template_path(&st, &load_config_with_root(&st.config_path, Some(&st.root)).unwrap());
    let f = load_template_file(&tpl_path).unwrap();
    assert_eq!(f.templates.iter().filter(|t| t.kind == "family").count(), 0, "同名改 kind 后旧 family 模板必须为 0");
    assert!(f.templates.iter().all(|t| t.kind == "guest" && t.name == "张三"));
    let store = template_store_from_file(&f).unwrap();
    assert_eq!(store.best_match(&emb(20)).map(|m| (m.0, m.1)), Some(("张三".to_string(), PersonKind::Guest)));

    // 同 (guest, 张三) 再增强标记：走原 0.95 去重，不重复追加
    let after_bytes = fs::read(&tpl_path).unwrap();
    let r3 = mark_person_impl(&st, &mark_req(pid, cid, "name", Some("张三"), Some("guest"))).unwrap();
    assert_eq!(r3.templates_added, 0);
    assert_eq!(r3.templates_total, f.templates.len() as u32);
    assert_eq!(fs::read(&tpl_path).unwrap(), after_bytes, "同身份去重增强无新增时文件字节不变");
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn t5_ignore_block_clear_templates_and_prevent_bypass() {
    let st = app_state("ignore_block_tpl");
    init_vision(&st);
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pa, ca, _) = insert_person_dims(&st, &conn, "stranger", None, &[30, 31], 1000);
    let (pb, cb, _) = insert_person_dims(&st, &conn, "known", Some("小李"), &[40, 41], 2000);
    drop(conn);

    // family 张三 → ignore
    mark_person_impl(&st, &mark_req(pa, ca, "name", Some("张三"), Some("family"))).unwrap();
    let tpl_path = template_path(&st, &load_config_with_root(&st.config_path, Some(&st.root)).unwrap());
    let before_ignore = load_template_file(&tpl_path).unwrap();
    assert!(template_store_from_file(&before_ignore).unwrap().best_match(&emb(30)).unwrap().0 == "张三");

    mark_person_impl(&st, &mark_req(pa, ca, "ignore", None, None)).unwrap();
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    assert_eq!(person_row(&conn, pa).0, "ignored");
    drop(conn);
    let after_ignore = load_template_file(&tpl_path).unwrap();
    assert!(!after_ignore.templates.iter().any(|t| t.name == "张三"), "ignore 后必须清除该人识别模板防绕过");
    let store_ig = template_store_from_file(&after_ignore).unwrap();
    let d = store_ig.decide(&emb(30), 0.65, 0.45);
    assert_eq!(d.0, rw_vision::Decision::Stranger, "ignore 后原向量不得再命中旧身份模板: {d:?}");

    // legacy known 小李 → block → restore
    mark_person_impl(&st, &mark_req(pb, cb, "name", Some("小李"), Some("known"))).unwrap();
    mark_person_impl(&st, &mark_req(pb, cb, "block", None, None)).unwrap();
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    assert_eq!(person_row(&conn, pb).0, "blocked");
    drop(conn);
    let after_block = load_template_file(&tpl_path).unwrap();
    assert!(!after_block.templates.iter().any(|t| t.name == "小李"), "block 后必须清除 legacy known 模板");
    assert_eq!(template_store_from_file(&after_block).unwrap().decide(&emb(40), 0.65, 0.45).0, rw_vision::Decision::Stranger);

    mark_person_impl(&st, &mark_req(pb, cb, "restore", None, None)).unwrap();
    let f_restore = load_template_file(&tpl_path).unwrap();
    assert!(!f_restore.templates.iter().any(|t| t.name == "小李"), "restore 后同样不得残留旧身份模板");
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn t5_split_removes_only_matching_templates_and_rolls_back_on_error() {
    let st = app_state("split_tpl");
    init_vision(&st);
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pid, cid, ids) = insert_person_dims(&st, &conn, "stranger", None, &[50, 200], 1000);
    drop(conn);

    let r = mark_person_impl(&st, &mark_req(pid, cid, "name", Some("张三"), Some("family"))).unwrap();
    assert_eq!(r.templates_added, 2);
    let tpl_path = template_path(&st, &load_config_with_root(&st.config_path, Some(&st.root)).unwrap());
    let split_vec = emb(50);
    let other_vec = emb(200);

    // 模拟 index.split 失败（trigger 拒绝插入新 cluster）：模板文件必须字节级回滚
    {
        let conn = Connection::open(st.paths.vision_db()).unwrap();
        conn.execute_batch("CREATE TRIGGER t5_fail_split BEFORE INSERT ON clusters BEGIN SELECT RAISE(ABORT, 'forced split fail'); END;").unwrap();
    }
    let before_fail_bytes = fs::read(&tpl_path).unwrap();
    let mut sreq = mark_req(pid, cid, "split", None, None);
    sreq.embedding_id = Some(ids[0]);
    let err = mark_person_impl(&st, &sreq);
    assert!(err.is_err(), "trigger 强制 split 失败时 mark_person 必须返回 Err");
    assert_eq!(fs::read(&tpl_path).unwrap(), before_fail_bytes, "split 失败时 templates.json 必须恢复原字节");
    {
        let conn = Connection::open(st.paths.vision_db()).unwrap();
        conn.execute_batch("DROP TRIGGER t5_fail_split").unwrap();
    }

    // 正常拆分第一条向量：与 split_vec 高度相似的归属模板被移除，另一组不相似模板保留
    let res = mark_person_impl(&st, &sreq).unwrap();
    assert!(res.ok);
    let f = load_template_file(&tpl_path).unwrap();
    assert!(
        !f.templates.iter().any(|t| cos_sim(&t.emb, &split_vec.0) >= 0.9995),
        "split 后不得残留与被拆向量匹配的模板"
    );
    assert!(
        f.templates.iter().any(|t| t.name == "张三" && cos_sim(&t.emb, &other_vec.0) >= 0.9995),
        "另一组不相似向量的原人模板必须保留（不能全删该人模板）"
    );
    let store = template_store_from_file(&f).unwrap();
    assert_eq!(store.decide(&split_vec, 0.65, 0.45).0, rw_vision::Decision::Stranger, "被拆向量不再被旧模板识别为原人");
    assert_eq!(store.best_match(&other_vec).map(|m| (m.0, m.1)), Some(("张三".to_string(), PersonKind::Family)));
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn t5_merge_rejects_ignored_blocked_targets_without_writes() {
    let st = app_state("merge_reject_ignored");
    init_vision(&st);
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (spid, scid, _) = insert_person_dims(&st, &conn, "guest", Some("源人"), &[60], 1000);
    let (ipid, icid, _) = insert_person_dims(&st, &conn, "ignored", Some("已忽略者"), &[61], 2000);
    let (bpid, bcid, _) = insert_person_dims(&st, &conn, "blocked", Some("已拉黑者"), &[62], 3000);
    drop(conn);

    let tpl_path = template_path(&st, &load_config_with_root(&st.config_path, Some(&st.root)).unwrap());
    let v = emb(60).0.to_vec();
    let tpl_json = serde_json::json!({
        "templates": [
            {"name": "源人", "kind": "guest", "variant": "s0", "emb": v},
            {"name": "已忽略者", "kind": "ignored", "variant": "i0", "emb": emb(61).0.to_vec()},
            {"name": "已拉黑者", "kind": "blocked", "variant": "b0", "emb": emb(62).0.to_vec()}
        ]
    });
    fs::write(&tpl_path, serde_json::to_string_pretty(&tpl_json).unwrap()).unwrap();

    for (tpid, tcid, want_kind) in [(ipid, icid, "ignored"), (bpid, bcid, "blocked")] {
        let tpl_before = fs::read(&tpl_path).unwrap();
        let db_before = fs::read(st.paths.vision_db()).unwrap();
        let err = merge_person_impl(&st, spid, scid, tpid, tcid).expect_err("ignored/blocked 目标必须拒绝合并");
        assert!(err.contains("不能合并到已忽略或已拉黑的人物"), "错误文案应明确: {err}");
        assert_eq!(fs::read(&tpl_path).unwrap(), tpl_before, "{want_kind} 目标被拒后模板文件字节不得变");
        assert_eq!(fs::read(st.paths.vision_db()).unwrap(), db_before, "{want_kind} 目标被拒后 vision.db 字节不得变");
    }
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn t5_merge_preserves_target_kind_and_template_ownership() {
    let st = app_state("merge_kind_owner");
    init_vision(&st);
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (spid, scid, _) = insert_person_dims(&st, &conn, "guest", Some("访客乙"), &[71], 1000);
    let (tpid, tcid, _) = insert_person_dims(&st, &conn, "family", Some("家人甲"), &[70], 2000);
    drop(conn);

    let tpl_path = template_path(&st, &load_config_with_root(&st.config_path, Some(&st.root)).unwrap());
    let tpl_json = serde_json::json!({
        "templates": [
            {"name": "家人甲", "kind": "family", "variant": "t0", "emb": emb(70).0.to_vec()},
            {"name": "访客乙", "kind": "guest", "variant": "s0", "emb": emb(71).0.to_vec()},
            {"name": "路人", "kind": "known", "variant": "o0", "emb": emb(80).0.to_vec()}
        ]
    });
    fs::write(&tpl_path, serde_json::to_string_pretty(&tpl_json).unwrap()).unwrap();

    let res = merge_person_impl(&st, spid, scid, tpid, tcid).unwrap();
    assert_eq!(res.merged_templates, 1);
    let f: TemplateFile = load_template_file(&tpl_path).unwrap();
    let target_tpls: Vec<_> = f.templates.iter().filter(|t| t.name == "家人甲").collect();
    assert_eq!(target_tpls.len(), 2);
    assert!(target_tpls.iter().all(|t| t.kind == "family"), "family 目标合并后模板 kind 必须为 family 而非压成 known");
    assert!(target_tpls.iter().all(|t| t.person_id == Some(tpid)), "合并后目标所有模板 person_id 必须指向目标 person_id");
    assert!(!f.templates.iter().any(|t| t.name == "访客乙"), "源名模板已改到目标名下");
    assert_eq!(f.templates.iter().filter(|t| t.name == "路人" && t.kind == "known").count(), 1, "第三方模板不得改动");

    let store = template_store_from_file(&f).unwrap();
    assert_eq!(store.best_match(&emb(71)).map(|m| (m.0, m.1)), Some(("家人甲".to_string(), PersonKind::Family)));

    let conn = Connection::open(st.paths.vision_db()).unwrap();
    assert_eq!(person_row(&conn, tpid).0, "family", "目标 DB kind 不变");
    let _ = fs::remove_dir_all(&st.root);
}

use rw_app::TemplateEntry;
use rw_app::save_template_file;

#[test]
fn t5_third_party_explicit_person_id_never_deleted_or_renamed() {
    let st = app_state("third_party_guard");
    init_vision(&st);
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (spid, scid, _) = insert_person_dims(&st, &conn, "stranger", None, &[110], 1000);
    let (other_pid, _, _) = insert_person_dims(&st, &conn, "family", Some("张三"), &[111], 2000);
    let (tpid, tcid, _) = insert_person_dims(&st, &conn, "family", Some("家人甲"), &[112], 3000);
    drop(conn);

    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let tpl_path = template_path(&st, &cfg);
    // 第三方模板显式 person_id=other_pid，但名字恰好也是 张三 / 源名
    let third_tpl = TemplateEntry {
        name: "张三".into(), kind: "family".into(), variant: "third".into(), emb: emb(115).0.to_vec(),
        cluster_id: None, person_id: Some(other_pid), embedding_id: None,
    };
    let third_src_named = TemplateEntry {
        name: "改名源".into(), kind: "family".into(), variant: "third2".into(), emb: emb(116).0.to_vec(),
        cluster_id: None, person_id: Some(other_pid), embedding_id: None,
    };
    save_template_file(&tpl_path, &TemplateFile { templates: vec![third_tpl.clone(), third_src_named.clone()] }).unwrap();

    // 对 pid=spid 标记 张三/family：显式属于 other_pid 的 张三 模板绝不被删
    mark_person_impl(&st, &mark_req(spid, scid, "name", Some("张三"), Some("family"))).unwrap();
    let f1 = load_template_file(&tpl_path).unwrap();
    assert!(f1.templates.iter().any(|t| t.variant == "third" && t.person_id == Some(other_pid)), "改标不得误删第三方显式归属模板");

    // 合并另一个源人物（改名源）进目标（家人甲）：第三方显式归属模板不并入
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (src_pid, src_cid, _) = insert_person_dims(&st, &conn, "family", Some("改名源"), &[117], 4000);
    drop(conn);
    merge_person_impl(&st, src_pid, src_cid, tpid, tcid).unwrap();
    let f2 = load_template_file(&tpl_path).unwrap();
    let t3 = f2.templates.iter().find(|t| t.variant == "third2").unwrap();
    assert_eq!(t3.name, "改名源", "显式归属第三方的同名模板不得被源改名并入");
    assert_eq!(t3.person_id, Some(other_pid));
    assert_eq!(t3.kind, "family");
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn t5_split_by_embedding_id_and_restore_by_person_id() {
    let st = app_state("split_by_eid");
    init_vision(&st);
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pid, cid, ids) = insert_person_dims(&st, &conn, "stranger", None, &[120, 122], 1000);
    drop(conn);

    mark_person_impl(&st, &mark_req(pid, cid, "name", Some("拆分人"), Some("guest"))).unwrap();
    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let tpl_path = template_path(&st, &cfg);
    let mut file = load_template_file(&tpl_path).unwrap();
    // 加一个显式 embedding_id 指向 ids[0] 的模板（向量也一致），并断言其它模板不受影响
    assert!(file.templates.iter().all(|t| t.person_id == Some(pid) && t.cluster_id == Some(cid)));
    file.templates.push(TemplateEntry {
        name: "拆分人".into(), kind: "guest".into(), variant: "byid".into(), emb: emb(121).0.to_vec(),
        cluster_id: Some(cid), person_id: Some(pid), embedding_id: Some(ids[0]),
    });
    save_template_file(&tpl_path, &file).unwrap();

    let mut req = mark_req(pid, cid, "split", None, None);
    req.embedding_id = Some(ids[0]);
    mark_person_impl(&st, &req).unwrap();
    let after = load_template_file(&tpl_path).unwrap();
    assert!(!after.templates.iter().any(|t| t.embedding_id == Some(ids[0]) || t.variant == "byid" || cos_sim(&t.emb, &emb(120).0) >= 0.9995));

    // restore 清理带归属的残留模板（即便 ignore 已清过一次，再塞入带 person_id 的残留也应清掉）
    mark_person_impl(&st, &mark_req(pid, cid, "ignore", None, None)).unwrap();
    let mut f_ig = load_template_file(&tpl_path).unwrap();
    f_ig.templates.push(TemplateEntry {
        name: "拆分人".into(), kind: "guest".into(), variant: "residual".into(), emb: emb(120).0.to_vec(),
        cluster_id: Some(cid), person_id: Some(pid), embedding_id: None,
    });
    save_template_file(&tpl_path, &f_ig).unwrap();
    mark_person_impl(&st, &mark_req(pid, cid, "restore", None, None)).unwrap();
    let f_res = load_template_file(&tpl_path).unwrap();
    assert!(!f_res.templates.iter().any(|t| t.person_id == Some(pid)), "restore 必须按归属清掉该人残留模板");
    let _ = fs::remove_dir_all(&st.root);
}

fn four_tables_snapshot(conn: &Connection) -> (Vec<(i64, String, Option<String>)>, Vec<(i64, i64)>, Vec<(i64, i64, Option<i64>)>, Vec<(i64, i64)>) {
    let persons = {
        let mut s = conn.prepare("SELECT id, kind, name FROM persons ORDER BY id").unwrap();
        let r = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))).unwrap();
        r.map(|x| x.unwrap()).collect()
    };
    let clusters = {
        let mut s = conn.prepare("SELECT id, person_id FROM clusters ORDER BY id").unwrap();
        let r = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).unwrap();
        r.map(|x| x.unwrap()).collect()
    };
    let embs = {
        let mut s = conn.prepare("SELECT id, person_id, cluster_id FROM embeddings ORDER BY id").unwrap();
        let r = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?))).unwrap();
        r.map(|x| x.unwrap()).collect()
    };
    let reps = {
        let mut s = conn.prepare("SELECT cluster_id, idx FROM cluster_reps ORDER BY cluster_id, idx").unwrap();
        let r = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).unwrap();
        r.map(|x| x.unwrap()).collect()
    };
    (persons, clusters, embs, reps)
}

#[test]
fn t5_fix1_split_mid_failure_db_and_templates_untouched() {
    let st = app_state("fix1_split_mid");
    init_vision(&st);
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (pid, cid, ids) = insert_person_dims(&st, &conn, "stranger", None, &[130, 131], 1000);
    drop(conn);
    mark_person_impl(&st, &mark_req(pid, cid, "name", Some("拆分乙"), Some("family"))).unwrap();

    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let tpl_path = template_path(&st, &cfg);
    let tpl_before = fs::read(&tpl_path).unwrap();

    let conn = Connection::open(st.paths.vision_db()).unwrap();
    conn.execute_batch("CREATE TRIGGER t5_fix1_mid_fail BEFORE UPDATE ON clusters BEGIN SELECT RAISE(FAIL, 'forced mid split fail'); END;").unwrap();
    let db_before = four_tables_snapshot(&conn);
    drop(conn);

    let mut req = mark_req(pid, cid, "split", None, None);
    req.embedding_id = Some(ids[0]);
    let err = mark_person_impl(&st, &req);
    assert!(err.is_err(), "中途失败应返回 Err");
    assert_eq!(fs::read(&tpl_path).unwrap(), tpl_before, "失败时 templates.json 字节必须恢复");
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let db_after = four_tables_snapshot(&conn);
    assert_eq!(db_after, db_before, "失败回滚后 persons/clusters/embeddings/cluster_reps 必须完全未变");
    conn.execute_batch("DROP TRIGGER t5_fix1_mid_fail").unwrap();
    drop(conn);

    // 去掉故障注入后重试成功
    let res_ok = mark_person_impl(&st, &req).unwrap();
    assert!(res_ok.ok);
    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn t5_fix1_merge_voice_rules_migrate_to_target_kind() {
    use rw_app::people::save_person_voice_rule_impl;
    use rw_app::voice_rules::{raw_rules_from_app, resolve_voice_decision, VoiceIdentity, VoiceRuleSet};

    let st = app_state("fix1_merge_voice_kind");
    init_vision(&st);
    let conn = Connection::open(st.paths.vision_db()).unwrap();
    let (spid, scid, _) = insert_person_dims(&st, &conn, "guest", Some("源客"), &[140], 1000);
    let (tpid, tcid, _) = insert_person_dims(&st, &conn, "family", Some("目标家人"), &[141], 2000);
    drop(conn);

    save_person_voice_rule_impl(
        &st, Some("源客".into()), "guest".into(), None, "客到".into(), Some(9), true, false,
    ).unwrap();

    let before_cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let mut before_set = VoiceRuleSet::from_app_config(&before_cfg);
    before_set.enabled = true;
    let before_d = resolve_voice_decision(&before_set, &VoiceIdentity { name: Some("源客"), kind: "guest_enter", cluster_id: Some(scid), hits: 1 });
    assert_eq!(before_d.text, "客到", "夹具确认源专属规则原本可命中: {before_d:?}");

    merge_person_impl(&st, spid, scid, tpid, tcid).unwrap();

    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let raw = raw_rules_from_app(&cfg);
    let target_rules: Vec<_> = raw.iter().filter(|r| r.get("name").and_then(|v| v.as_str()) == Some("目标家人")).collect();
    assert_eq!(target_rules.len(), 1, "目标名下专属规则应保留 1 条: {raw:?}");
    assert_eq!(target_rules[0].get("kind").and_then(|v| v.as_str()), Some("family"), "迁入目标名的规则 kind 必须迁移为 family: {target_rules:?}");
    assert!(!raw.iter().any(|r| r.get("name").and_then(|v| v.as_str()) == Some("目标家人")
        && r.get("kind").and_then(|v| v.as_str()) == Some("guest")), "不得残留指向目标名的 guest kind 规则");
    assert!(!raw.iter().any(|r| r.get("name").and_then(|v| v.as_str()) == Some("源客")), "源名规则不应残留");

    let mut set = VoiceRuleSet::from_app_config(&cfg);
    set.enabled = true;
    let d = resolve_voice_decision(&set, &VoiceIdentity { name: Some("目标家人"), kind: "family_enter", cluster_id: Some(tcid), hits: 1 });
    assert_eq!(d.text, "客到", "family_enter 应命中迁移后的家人专属文案: {d:?}");
    assert!(d.enabled, "显式 enabled:true 的家人专属规则应能播报: {d:?}");
    let _ = fs::remove_dir_all(&st.root);
}
