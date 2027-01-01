use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::{params, Connection};
use rw_app::people::{get_owner_detail_impl, norm_path_key};
use rw_app::{save_template_file, template_path, AppState, TemplateEntry, TemplateFile};
use rw_core::load_config_with_root;
use rw_vision::{ClusterConfig, Embedding, StrangerIndex, EMBED_DIM};

fn temp_root(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("rw-v029-{}-{}-{}", std::process::id(), tag, n));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn app_state(tag: &str) -> AppState {
    let root = temp_root(tag);
    fs::write(root.join("config.yaml"), "voice:\n  enabled: true\n").unwrap();
    fs::create_dir_all(root.join("data/captures")).unwrap();
    fs::create_dir_all(root.join("data/identity")).unwrap();
    AppState::new(root)
}

fn emb_blob(seed: usize) -> Vec<f32> {
    let mut e = Embedding([0.0; EMBED_DIM]);
    e.0[seed % EMBED_DIM] = 1.0;
    e.0.to_vec()
}

fn tpl(name: &str, kind: &str, seed: usize, variant: &str) -> TemplateEntry {
    TemplateEntry { name: name.into(), kind: kind.into(), variant: variant.into(), emb: emb_blob(seed), cluster_id: None, person_id: None, embedding_id: None }
}

fn save_templates(st: &AppState, templates: Vec<TemplateEntry>) {
    let cfg = load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    let path = template_path(st, &cfg);
    save_template_file(&path, &TemplateFile { templates }).unwrap();
}

fn init_outbox(st: &AppState) {
    let db = rw_core::Db::open(&st.paths.outbox_db()).unwrap();
    drop(db);
}

fn insert_event(st: &AppState, ts_ms: i64, kind: &str, snap: Option<&str>) -> i64 {
    let conn = Connection::open(st.paths.outbox_db()).unwrap();
    conn.execute(
        "INSERT INTO events(ts_ms, kind, label, person_id, cluster_id, name, snapshot_path) VALUES(?1, ?2, '本人', NULL, NULL, '本人', ?3)",
        params![ts_ms, kind, snap],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn make_sample(st: &AppState, name: &str) -> String {
    let p = st.paths.captures_dir().join(name);
    fs::write(&p, b"fake-jpg").unwrap();
    p.to_string_lossy().to_string()
}

#[test]
fn owner_detail_without_vision_db_dedups_and_filters_snapshots() {
    let st = app_state("no_vision");
    assert!(!st.paths.vision_db().exists(), "前置条件：不存在 vision.db");
    save_templates(
        &st,
        vec![
            tpl("阿强", "owner", 1, "day"),
            tpl("阿强", "owner", 2, "dark"),
            tpl("阿强", "owner", 3, "side"),
            tpl("邻居", "known", 4, "day"),
        ],
    );
    init_outbox(&st);

    let p_old = make_sample(&st, "owner_old.jpg");
    let p_mid = make_sample(&st, "owner_mid.jpg");
    let p_new = make_sample(&st, "owner_new.jpg");
    let p_new_dup = p_new.replace('/', "\\").to_ascii_uppercase();
    let other_snap = make_sample(&st, "other_known.jpg");
    let missing = st.paths.captures_dir().join("missing.jpg").to_string_lossy().to_string();
    // 真实存在但不在 safe_media 放行目录内的文件（root 根目录下）
    let out_of_scope = st.root.join("outside_media.jpg");
    fs::write(&out_of_scope, b"secret").unwrap();
    let out_of_scope_raw = out_of_scope.to_string_lossy().to_string();

    let _ev_old = insert_event(&st, 1000, "owner_enter", Some(&p_old));
    let _ev_mid = insert_event(&st, 2000, "owner_enter", Some(&p_mid));
    let _ev_dup_old = insert_event(&st, 3000, "owner_enter", Some(&p_new));
    let ev_dup_new = insert_event(&st, 4000, "owner_enter", Some(&p_new_dup));
    let _ev_missing = insert_event(&st, 5000, "owner_enter", Some(&missing));
    let _ev_outside = insert_event(&st, 6000, "owner_enter", Some(&out_of_scope_raw));
    let _ev_null = insert_event(&st, 7000, "owner_enter", None);
    let _ev_other = insert_event(&st, 9999, "known_enter", Some(&other_snap));

    let d = get_owner_detail_impl(&st).expect("无 vision.db 也应返回本人详情");
    assert_eq!(d.person_id, 0);
    assert_eq!(d.cluster_id, 0);
    assert_eq!(d.kind, "owner");
    assert_eq!(d.kind_category, "owner");
    assert_eq!(d.name, "阿强");
    assert_eq!(d.raw_name.as_deref(), Some("阿强"));
    assert!(!d.avatar_locked);
    assert_eq!(d.template_count, 3);
    assert_eq!(d.template_kinds, vec!["owner".to_string()]);

    assert_eq!(d.hits, 7, "owner_enter 事件总数（含无快照/失效快照），不含 known_enter");
    assert_eq!(d.first_seen, 1000);
    assert_eq!(d.last_seen, 7000);

    assert_eq!(d.sample_total, 3, "去重且剔除不存在/越界/非本人快照后共 3 张");
    assert_eq!(d.samples.len(), 3);
    let paths: Vec<&str> = d.samples.iter().map(|s| s.face_path.as_str()).collect();
    assert_eq!(d.samples[0].created_at, 4000, "最新有效去重样本在前且保留最新 ts_ms");
    assert_eq!(d.samples[0].event_id, Some(ev_dup_new), "保留最新一条事件 id");
    assert_eq!(d.samples[0].source, "本人事件抓拍");
    assert_eq!(d.samples[0].quality, 0.0);
    assert!(!d.samples[0].is_best_face);
    let norm_paths: Vec<String> = paths.iter().map(|p| norm_path_key(p)).collect();
    assert_eq!(
        norm_paths,
        vec![norm_path_key(&p_new), norm_path_key(&p_mid), norm_path_key(&p_old)],
        "顺序与去重路径不符：{paths:?}"
    );
    assert_eq!(d.best_face_path.as_deref(), Some(d.samples[0].face_path.as_str()));
    for s in &d.samples {
        assert_eq!(st.safe_media(&s.face_path).as_deref(), Some(s.face_path.as_str()));
    }

    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn owner_detail_with_empty_vision_db_returns_ok() {
    let st = app_state("empty_vision");
    save_templates(&st, vec![tpl("本人", "owner", 5, "day")]);
    let idx = StrangerIndex::open(
        &st.paths.vision_db(),
        ClusterConfig { cluster_threshold: 0.6, prompt_after_hits: 3, hit_dedup_ms: 1000 },
    )
    .unwrap();
    drop(idx);
    assert!(st.paths.vision_db().is_file());

    init_outbox(&st);
    let snap = make_sample(&st, "owner_only.jpg");
    let ev_id = insert_event(&st, 12345, "owner_enter", Some(&snap));

    let d = get_owner_detail_impl(&st).expect("有 vision.db 但无人物簇也应返回本人详情");
    assert_eq!((d.person_id, d.cluster_id), (0, 0));
    assert_eq!(d.name, "本人");
    assert_eq!(d.raw_name.as_deref(), Some("本人"));
    assert_eq!(d.template_count, 1);
    assert_eq!(d.hits, 1);
    assert_eq!(d.first_seen, 12345);
    assert_eq!(d.last_seen, 12345);
    assert_eq!(d.sample_total, 1);
    assert_eq!(d.samples.len(), 1);
    assert_eq!(d.samples[0].event_id, Some(ev_id));

    let _ = fs::remove_dir_all(&st.root);
}

#[test]
fn owner_detail_errors_without_owner_template_and_handles_missing_outbox() {
    let st = app_state("no_owner_tpl");
    init_outbox(&st);
    save_templates(&st, vec![tpl("熟人甲", "known", 6, "day")]);
    let err = get_owner_detail_impl(&st).expect_err("没有 kind=owner 模板必须返回 Err");
    assert!(!err.trim().is_empty(), "错误信息不能为空");
    let _ = fs::remove_dir_all(&st.root);

    let st2 = app_state("no_outbox");
    save_templates(&st2, vec![tpl("本人", "owner", 7, "day")]);
    assert!(!st2.paths.outbox_db().exists(), "前置条件：不创建 outbox.db");
    let d = get_owner_detail_impl(&st2).expect("无 outbox.db 但有 owner 模板应返回空样本 Ok");
    assert!(d.samples.is_empty());
    assert_eq!(d.sample_total, 0);
    assert_eq!(d.best_face_path, None);
    assert_eq!((d.hits, d.first_seen, d.last_seen), (0, 0, 0));
    assert_eq!(d.template_count, 1);
    assert_eq!(d.name, "本人");
    assert!(!st2.paths.outbox_db().exists(), "只读查询不得顺手创建 outbox.db");
    assert!(!st2.paths.vision_db().exists(), "不得创建 vision.db");

    let _ = fs::remove_dir_all(&st2.root);
}
