//! B3a IPC 契约与设置扩展集成测试（全部只在临时目录夹具操作）。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::Connection;
use serde_json::json;
use rw_core::retention::CleanupLock;
use rw_core::store::Db;
use rw_core::DataPaths;
use rw_app::{
    build_event_where, delete_events_impl, delete_events_with, get_settings_impl, get_storage_stats_impl,
    list_event_ids_impl, list_events_filtered_impl, preview_delete_events_impl, run_auto_cleanup_now_impl,
    save_settings_impl, AppState, EventFilter, SettingsPatch,
};

fn unique_seq() -> usize {
    static S: AtomicUsize = AtomicUsize::new(0);
    S.fetch_add(1, Ordering::SeqCst)
}

struct Fx { root: PathBuf }
impl Fx {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("rw-app-b3a-{}-{}-{}", std::process::id(), tag, unique_seq()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data/captures")).unwrap();
        fs::write(root.join("config.yaml"), "snapshot:\n  keep_days: 30\nstorage:\n  max_total_gb: 20\n  min_free_gb: 3\n").unwrap();
        Self { root }
    }
    fn state(&self) -> AppState { AppState::new(self.root.clone()) }
    fn cap(&self, name: &str) -> PathBuf { self.root.join("data/captures").join(name) }
    fn write(&self, p: &Path, bytes: &[u8]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }
    fn db(&self) -> Db { Db::open(&DataPaths::new(&self.root).outbox_db()).unwrap() }
    fn event(&self, db: &Db, id: i64, ts: i64, kind: &str, label: &str, name: Option<&str>, snap: Option<&Path>, vid: Option<&Path>) {
        db.with_conn(|c| {
            c.execute(
                "INSERT INTO events(id,ts_ms,kind,label,name,snapshot_path,video_path) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                rusqlite::params![id, ts, kind, label, name, snap.map(|p| p.to_string_lossy().to_string()), vid.map(|p| p.to_string_lossy().to_string())],
            ).unwrap();
            Ok(())
        }).unwrap();
    }
    fn vision(&self, refs: &[&Path]) {
        let vdb = DataPaths::new(&self.root).vision_db();
        fs::create_dir_all(vdb.parent().unwrap()).unwrap();
        let c = Connection::open(vdb).unwrap();
        c.execute_batch("CREATE TABLE IF NOT EXISTS clusters(id INTEGER PRIMARY KEY, best_face_path TEXT); CREATE TABLE IF NOT EXISTS embeddings(id INTEGER PRIMARY KEY, face_path TEXT);").unwrap();
        for (i, p) in refs.iter().enumerate() {
            c.execute("INSERT INTO clusters(id,best_face_path) VALUES(?1,?2)", rusqlite::params![i as i64 + 1, p.to_string_lossy().to_string()]).unwrap();
        }
    }
}
impl Drop for Fx { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); } }

fn real_remove(batch: &[PathBuf]) -> Vec<bool> {
    batch.iter().map(|p| { let _ = fs::remove_file(p); !p.exists() }).collect()
}

#[test]
fn event_filter_where_categories_ranges_query_and_ids() {
    let fx = Fx::new("filter");
    let st = fx.state();
    let ids_none = list_event_ids_impl(&st, None, None).unwrap();
    assert!(ids_none.is_empty());
    assert!(!fx.root.join("var/db/outbox.db").exists(), "只读查询不创建 DB");

    let db = fx.db();
    fx.event(&db, 1, 1000, "owner_enter", "本人进入", None, None, None);
    fx.event(&db, 2, 2000, "owner", "本人", Some("Alec"), None, None);
    fx.event(&db, 3, 3000, "known_friend", "熟人", Some("张三"), None, None);
    fx.event(&db, 4, 4000, "stranger_enter", "陌生人进入", None, None, None);
    fx.event(&db, 5, 5000, "stranger_mark_prompt", "陌生人提醒", None, None, None);
    fx.event(&db, 6, 6000, "system_other", "other", Some("Percent%Value"), None, None);
    drop(db);

    let f_owner = EventFilter { kind_category: Some("owner".into()), ..Default::default() };
    assert_eq!(list_event_ids_impl(&st, Some(f_owner), None).unwrap(), vec![2, 1]);
    let f_known = EventFilter { kind_category: Some("known".into()), ..Default::default() };
    assert_eq!(list_event_ids_impl(&st, Some(f_known), None).unwrap(), vec![3]);
    let f_str = EventFilter { kind_category: Some("stranger".into()), ..Default::default() };
    assert_eq!(list_event_ids_impl(&st, Some(f_str.clone()), None).unwrap(), vec![5, 4], "stranger_enter 与 stranger_mark_prompt 都属于 stranger");
    let f_unknown = EventFilter { kind_category: Some("alien".into()), ..Default::default() };
    assert_eq!(
        list_event_ids_impl(&st, Some(f_unknown), None).unwrap().len(),
        0,
        "T9：未知类别显式返回空集（不再静默忽略当全量）"
    );

    let range = EventFilter { from_ts_ms: Some(2000), to_ts_ms: Some(5000), ..Default::default() };
    assert_eq!(list_event_ids_impl(&st, Some(range), None).unwrap(), vec![4, 3, 2], "左闭右开 [2000,5000)");

    let q = EventFilter { query: Some("  张三  ".into()), ..Default::default() };
    assert_eq!(list_event_ids_impl(&st, Some(q), None).unwrap(), vec![3]);
    let q_case = EventFilter { query: Some("ALEC".into()), ..Default::default() };
    assert_eq!(list_event_ids_impl(&st, Some(q_case), None).unwrap(), vec![2]);
    let q_pct = EventFilter { query: Some("%".into()), ..Default::default() };
    assert_eq!(list_event_ids_impl(&st, Some(q_pct), None).unwrap(), vec![6], "% 不当通配符");

    assert_eq!(list_event_ids_impl(&st, None, Some(2)).unwrap(), vec![6, 5], "默认排序最新优先");
    assert_eq!(list_event_ids_impl(&st, None, Some(0)).unwrap().len(), 1, "limit 夹紧 >=1");
    let rows = list_events_filtered_impl(&st, 10, 0, Some(f_str)).unwrap();
    assert_eq!(rows.len(), 2);

    let (sql, params) = build_event_where(&EventFilter {
        kind_category: Some("owner".into()), from_ts_ms: Some(1), query: Some("a%b".into()), ..Default::default()
    });
    assert!(sql.starts_with("WHERE ") || sql.starts_with(" WHERE "));
    assert_eq!(params.len(), 2);

    // 参数序列化 camelCase 反序列化校验
    let de: EventFilter = serde_json::from_value(json!({"kindCategory":"known","fromTsMs":10,"toTsMs":99,"query":"x"})).unwrap();
    assert_eq!(de.kind_category.as_deref(), Some("known"));
    assert_eq!(de.from_ts_ms, Some(10));
}

#[test]
fn settings_storage_fields_and_patch_validation() {
    let fx = Fx::new("settings");
    let st = fx.state();
    let s0 = get_settings_impl(&st).unwrap();
    let v = serde_json::to_value(&s0).unwrap();
    assert_eq!(v["storage"]["auto_clean"], json!(true));
    assert_eq!(v["storage"]["min_free_gb"], json!(3.0));
    assert_eq!(v["storage"]["max_total_gb"], json!(20.0));

    let patch: SettingsPatch = serde_json::from_value(json!({"storage_auto_clean": false, "storage_min_free_gb": 1.5})).unwrap();
    let s1 = save_settings_impl(&st, &patch).unwrap();
    let v1 = serde_json::to_value(&s1).unwrap();
    assert_eq!(v1["storage"]["auto_clean"], json!(false));
    assert_eq!(v1["storage"]["min_free_gb"], json!(1.5));
    let local = fs::read_to_string(fx.root.join("config.local.yaml")).unwrap();
    assert!(local.contains("auto_clean: false") && local.contains("min_free_gb: 1.5"));
    let loaded = rw_core::load_config_with_root(&st.config_path, Some(&st.root)).unwrap();
    assert!(!loaded.storage.auto_clean);
    assert!((loaded.storage.min_free_gb - 1.5).abs() < 1e-9);

    for bad in [-0.1, 1000.5, f64::NAN, f64::INFINITY] {
        let p: SettingsPatch = serde_json::from_value(json!({"storage_min_free_gb": if bad.is_finite() { bad } else { 1001.0 }})).unwrap();
        assert!(save_settings_impl(&st, &p).is_err());
    }
    for okv in [0.0, 1000.0] {
        let p = SettingsPatch { storage_min_free_gb: Some(okv), ..Default::default() };
        assert!(save_settings_impl(&st, &p).is_ok());
    }
}

#[test]
fn preview_dto_camelcase_and_manual_options_lock_and_limits() {
    let fx = Fx::new("del");
    let st = fx.state();
    let p = preview_delete_events_impl(&st, vec![]).unwrap();
    assert_eq!(p.photo_count, 0);
    let v = serde_json::to_value(&p).unwrap();
    for k in ["requestedEvents", "foundEvents", "deletableEvents", "skippedInProgressEvents", "photoCount", "photoBytes", "videoCount", "videoBytes", "keptReferencedPhotos"] {
        assert!(v.get(k).is_some(), "缺 camelCase 字段 {k}");
    }
    assert!(preview_delete_events_impl(&st, vec![1; 50_001]).is_err());
    assert!(preview_delete_events_impl(&st, vec![]).unwrap().requested_events == 0);
    assert!(!fx.root.join("var").exists(), "空预览也绝不创建目录/DB");

    let jpg1 = fx.cap("1.jpg"); let mp4_1 = fx.cap("1.mp4");
    let jpg2 = fx.cap("2.jpg"); let mp4_2 = fx.cap("2.mp4");
    for p in [&jpg1, &mp4_1, &jpg2, &mp4_2] { fx.write(p, b"12345"); }
    let db = fx.db();
    fx.event(&db, 1, 1000, "owner_enter", "o", None, Some(&jpg1), Some(&mp4_1));
    fx.event(&db, 2, 2000, "stranger_enter", "s", None, Some(&jpg2), Some(&mp4_2));
    drop(db);

    // deletePhotos=false, deleteVideos=true -> jpg 保留 mp4 删；事件行都删
    let s = delete_events_with(&st, &[1], false, true, 1_000_000, &real_remove).unwrap();
    let sv = serde_json::to_value(&s).unwrap();
    for k in ["foundEvents", "deletedEvents", "deletedFiles", "failedFiles", "keptReferencedFiles", "skippedInProgressEvents", "removedOutboxRows", "bytesMovedToRecycle", "warnings"] {
        assert!(sv.get(k).is_some(), "缺 summary 字段 {k}");
    }
    assert_eq!(s.deleted_events, 1);
    assert_eq!(s.deleted_files, 1);
    assert!(jpg1.exists() && !mp4_1.exists());
    assert!(!fx.root.join("var/state/storage_cleanup.json").exists(), "手动删除不写自动 lastCleanup");

    // 锁占用时手动删除报友好错误且不删行
    let _held = CleanupLock::acquire(&fx.root, 2_000_000).unwrap().unwrap();
    let err = delete_events_with(&st, &[2], true, true, 2_000_001, &real_remove).unwrap_err();
    assert!(err.contains("已有清理任务正在执行"), "{err}");
    assert!(jpg2.exists() && mp4_2.exists());
}

#[test]
#[cfg(windows)]
fn manual_command_real_recycle_in_temp_dir() {
    let base = PathBuf::from("D:/Rust/tmp");
    fs::create_dir_all(&base).unwrap();
    let root = base.join(format!("b3a_app_recycle_{}_{}", std::process::id(), unique_seq()));
    fs::create_dir_all(root.join("data/captures")).unwrap();
    fs::write(root.join("config.yaml"), "storage:\n  max_total_gb: 20\n").unwrap();
    let st = AppState::new(root.clone());
    let db = Db::open(&st.paths.outbox_db()).unwrap();
    let jpg = root.join("data/captures/real.jpg");
    fs::write(&jpg, b"123456789").unwrap();
    db.with_conn(|c| {
        c.execute("INSERT INTO events(id,ts_ms,kind,label,snapshot_path) VALUES(1,1000,'owner_enter','o',?1)", rusqlite::params![jpg.to_string_lossy().to_string()]).unwrap();
        Ok(())
    }).unwrap();
    drop(db);
    let s = delete_events_impl(&st, vec![1], true, true).unwrap();
    assert_eq!(s.deleted_events, 1);
    assert_eq!(s.deleted_files, if jpg.exists() { 0 } else { 1 });
    assert!(s.deleted_files <= 1);
    if jpg.exists() { let _ = fs::remove_file(&jpg); }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn storage_stats_readonly_and_auto_now_physical_delete() {
    let fx = Fx::new("stats");
    let st = fx.state();
    let s0 = get_storage_stats_impl(&st).unwrap();
    assert_eq!(s0.total_bytes, 0);
    assert_eq!(s0.event_count, 0);
    assert!(s0.auto_clean);
    assert_eq!(s0.keep_days, 30);
    assert!((s0.max_total_gb - 20.0).abs() < 1e-9);
    assert!((s0.min_free_gb - 3.0).abs() < 1e-9);
    assert_eq!(s0.check_minutes, 10);
    assert!(s0.last_cleanup.is_none());
    assert!(!fx.root.join("var/db/outbox.db").exists());
    assert!(!fx.root.join("var/state").exists(), "stats 不创建 state 目录");

    let j_event = fx.cap("ev.jpg"); let v_event = fx.cap("ev.mp4");
    let j_orphan = fx.cap("orphan.jpg"); let j_ref = fx.cap("ref.jpg");
    fx.write(&j_event, &[1u8; 100]); fx.write(&v_event, &[1u8; 200]);
    fx.write(&j_orphan, &[1u8; 30]); fx.write(&j_ref, &[1u8; 40]);
    fx.write(&fx.cap("note.txt"), &[1u8; 10]);
    fx.vision(&[&j_ref]);
    let db = fx.db();
    fx.event(&db, 1, 1_000, "stranger_enter", "s", None, Some(&j_event), Some(&v_event));
    drop(db);

    let s = get_storage_stats_impl(&st).unwrap();
    assert_eq!(s.jpg_count, 3);
    assert_eq!(s.jpg_bytes, 170);
    assert_eq!(s.mp4_count, 1);
    assert_eq!(s.mp4_bytes, 200);
    assert_eq!(s.total_bytes, 380, "captures 所有普通文件总和含 txt 10 字节");
    assert_eq!(s.event_count, 1);
    assert_eq!(s.orphan_jpg_count, 1, "孤立 jpg 不含事件 snapshot 与 vision 引用样本");
    assert_eq!(s.orphan_jpg_bytes, 30);
    let jsv = serde_json::to_value(&s).unwrap();
    assert!(jsv.get("minFreeGb").is_some() && jsv.get("lastCleanup").is_some());

    // autoClean=false 时手动触发 run_auto_cleanup_now 仍执行；这里把 keep_days 改 1 并造 40 天老事件
    let mut policy_yaml = fs::read_to_string(&st.config_path).unwrap();
    policy_yaml.push_str("auto_clean_off_marker: ignored\n");
    fs::write(&st.config_path, policy_yaml).unwrap();
    let mut local = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    local = rw_core::config::merge_yaml(local, serde_yaml::from_str("storage:\n  auto_clean: false\nsnapshot: {}\n").unwrap());
    let _ = &mut local;
    // snapshot.keep_days 在顶层 snapshot 段
    let local_txt = "storage:\n  auto_clean: false\nsnapshot:\n  keep_days: 1\n";
    fs::write(fx.root.join("config.local.yaml"), local_txt).unwrap();
    let now = rw_core::now_ms();
    let old_jpg = fx.cap("old40.jpg");
    fx.write(&old_jpg, b"olddata");
    let db = fx.db();
    fx.event(&db, 99, now - 40 * 86_400_000, "stranger_enter", "s", None, Some(&old_jpg), None);
    // 把 mtime 也调老以便文件清理
    let t = std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 86_400);
    fs::File::options().write(true).open(&old_jpg).unwrap().set_modified(t).unwrap();
    drop(db);

    let r = run_auto_cleanup_now_impl(&st).unwrap();
    assert!(r.ran, "auto_clean=false 手动触发仍执行");
    assert_eq!(r.trigger, "manual_rules");
    assert!(r.skipped_reason.is_empty());
    assert!(r.removed_events >= 1);
    assert!(!old_jpg.exists(), "物理永久删除真释放测试文件");
    assert!(r.freed_bytes >= 7);
    let st_after = get_storage_stats_impl(&st).unwrap();
    assert!(st_after.last_cleanup.is_some());
    assert_eq!(st_after.last_cleanup.unwrap().trigger, "manual_rules");

    // 锁占用时返回 ran=false + skippedReason
    let _hold = CleanupLock::acquire(&fx.root, now + 10).unwrap().unwrap();
    let r2 = run_auto_cleanup_now_impl(&st).unwrap();
    assert!(!r2.ran);
    assert!(!r2.skipped_reason.is_empty());
}
