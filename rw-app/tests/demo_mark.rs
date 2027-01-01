//! P3c 演示副本验收：在 demo 副本上执行 mark_person，确认 DB 变 known、templates.json 新增模板且能命中。
//! 设置环境变量 RW_P3C_DEMO_SRC 指向演示根（如 D:/Rust/tmp/p3c_check/demo）时执行；未设置则跳过。
use std::fs;
use std::path::{Path, PathBuf};

use rw_app::{list_people_impl, mark_person_impl, AppState, MarkPersonReq};
use rw_vision::{Embedding, PersonKind, TemplateStore, EMBED_DIM};

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

#[test]
fn mark_person_on_demo_copy_updates_db_and_templates() {
    let src = match std::env::var("RW_P3C_DEMO_SRC") {
        Ok(v) if !v.trim().is_empty() => PathBuf::from(v.trim()),
        _ => {
            eprintln!("SKIP: RW_P3C_DEMO_SRC 未设置");
            return;
        }
    };
    assert!(src.join("var/db/vision.db").is_file(), "demo vision.db missing at {}", src.display());
    let dst = std::env::temp_dir().join(format!("rw-p3c-demo-copy-{}-{}", std::process::id(), rw_app::now_ms()));
    let _ = fs::remove_dir_all(&dst);
    copy_dir(&src, &dst).expect("copy demo");

    let st = AppState::new(dst.clone());
    let before = list_people_impl(&st);
    assert!(before.available, "{:?}", before.error);
    let target = before
        .people
        .iter()
        .find(|p| p.kind == "stranger" && p.recent_embedding_id.is_some())
        .expect("demo should contain a stranger with embeddings")
        .clone();
    eprintln!(
        "BEFORE person_id={} cluster_id={} kind={} hits={} emb={} recent_emb={:?}",
        target.person_id, target.cluster_id, target.kind, target.hits, target.embeddings_count, target.recent_embedding_id
    );

    let res = mark_person_impl(
        &st,
        &MarkPersonReq {
            person_id: target.person_id,
            cluster_id: target.cluster_id,
            action: "name".into(),
            name: Some("阿强".into()),
            kind: Some("family".into()),
            embedding_id: None,
        },
    )
    .expect("mark_person should succeed on demo copy");
    assert!(res.ok);
    assert!(res.templates_added >= 1);

    let after = list_people_impl(&st);
    let card = after.people.iter().find(|p| p.person_id == target.person_id).expect("person still listed");
    assert_eq!(card.kind, "family", "DB person kind must become family");
    assert_eq!(card.name.as_deref(), Some("阿强"));
    eprintln!(
        "AFTER  person_id={} kind={} name={:?} templates_count={} templates_added={}",
        card.person_id, card.kind, card.name, card.templates_count, res.templates_added
    );

    let tpl_path = dst.join("data/identity/templates.json");
    assert!(tpl_path.is_file(), "templates.json must be created");
    let raw = fs::read_to_string(&tpl_path).unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let arr = v["templates"].as_array().expect("templates array");
    assert!(!arr.is_empty());
    assert!(arr.iter().any(|t| t["name"] == "阿强" && t["kind"] == "family"));
    let first_emb: Vec<f32> = arr[0]["emb"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap() as f32).collect();
    let mut v512 = [0f32; EMBED_DIM];
    let n = first_emb.len().min(EMBED_DIM);
    v512[..n].copy_from_slice(&first_emb[..n]);
    let query = Embedding(v512).l2_normalized();
    let mut store = TemplateStore::new();
    for t in arr {
        let kind = PersonKind::from_str(t["kind"].as_str().unwrap()).unwrap();
        let emb: Vec<f32> = t["emb"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap() as f32).collect();
        let mut a = [0f32; EMBED_DIM];
        let m = emb.len().min(EMBED_DIM);
        a[..m].copy_from_slice(&emb[..m]);
        store.add(t["name"].as_str().unwrap(), kind, Embedding(a), t["variant"].as_str().unwrap_or(""));
    }
    let (hit_name, hit_kind, sim) = store.best_match(&query).expect("template store should match new template");
    assert_eq!(hit_name, "阿强");
    assert_eq!(hit_kind, PersonKind::Family);
    assert!(sim > 0.99, "sim={sim}");
    eprintln!("TEMPLATES count={} best_match=({hit_name}, {hit_kind:?}, sim={sim:.4})", arr.len());
    eprintln!("DEMO_MARK_OK root={}", dst.display());

    let _ = fs::remove_dir_all(&dst);
}
