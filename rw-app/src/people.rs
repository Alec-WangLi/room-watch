//! 人物详情、设头像、重命名、合并人物、语音规则与试听的后端可测实现。
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use rw_core::load_config_with_root;
use rw_vision::cluster::{ensure_avatar_schema, merge_person_into};

use crate::voice_rules::{
    build_selector, build_voice_rule_view, migrate_cluster_rule_for_name, migrate_rules_for_merge,
    migrate_rules_for_rename, migrate_source_cluster_rules_to_target, raw_rules_from_app,
    update_voice_rules_local, upsert_or_remove_raw_rule, PersonVoiceRuleView,
};
use crate::{
    entry_embedding, load_template_file, resolve_tool, run_tool, save_template_file, template_path,
    validate_person_name, AppState, TemplateEntry, TemplateFile, ToolOutput, TEMPLATE_CAP_PER_IDENTITY,
    TEMPLATE_DEDUP_COS,
};

const MAX_SAMPLES: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonSampleDto {
    pub face_path: String,
    pub quality: f32,
    pub source: String,
    pub created_at: i64,
    pub is_best_face: bool,
    pub event_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonDetailDto {
    pub person_id: i64,
    pub cluster_id: i64,
    pub name: String,
    pub raw_name: Option<String>,
    pub kind: String,
    pub kind_category: String,
    pub hits: i64,
    pub first_seen: i64,
    pub last_seen: i64,
    pub best_face_path: Option<String>,
    pub avatar_locked: bool,
    pub sample_total: usize,
    pub samples: Vec<PersonSampleDto>,
    pub template_count: usize,
    pub template_kinds: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenamePersonResult {
    pub person_id: i64,
    pub name: String,
    pub updated_templates: usize,
    pub updated_events: usize,
    pub migrated_voice_rules: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergePersonResult {
    pub target_person_id: i64,
    pub target_cluster_id: i64,
    pub moved_embeddings: usize,
    pub merged_templates: usize,
    pub updated_events: usize,
}

pub fn norm_path_key(s: &str) -> String {
    s.trim().replace('\\', "/").to_ascii_lowercase()
}

pub fn kind_category(kind: &str) -> String {
    match kind {
        "owner" | "known" | "stranger" => kind.to_string(),
        other => other.to_string(),
    }
}

fn open_vision_rw(state: &AppState) -> Result<Connection, String> {
    let db = state.paths.vision_db();
    if !db.is_file() {
        return Err("识别库不存在，尚未建立人物档案".into());
    }
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| format!("打开识别库失败：{e}"))?;
    conn.busy_timeout(Duration::from_millis(5000)).map_err(|e| format!("设置数据库超时失败：{e}"))?;
    ensure_avatar_schema(&conn)?;
    Ok(conn)
}

fn open_outbox_rw_if_exists(state: &AppState) -> Result<Option<Connection>, String> {
    let db = state.outbox_db();
    if !db.is_file() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| format!("打开事件库失败：{e}"))?;
    conn.busy_timeout(Duration::from_millis(5000)).map_err(|e| format!("设置事件库超时失败：{e}"))?;
    Ok(Some(conn))
}

fn restore_template_bytes(path: &Path, raw: &Option<Vec<u8>>) {
    match raw {
        Some(b) => {
            let _ = fs::write(path, b);
        }
        None => {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn get_person_detail_impl(state: &AppState, person_id: i64, cluster_id: i64) -> Result<PersonDetailDto, String> {
    let conn = open_vision_rw(state)?;
    let row: Option<(i64, String, Option<String>, i64, i64, i64, i64, Option<String>, bool)> = conn
        .query_row(
            "SELECT p.id, p.kind, p.name, c.id, c.hits, c.first_seen, c.last_seen, c.best_face_path, c.avatar_locked \
             FROM persons p JOIN clusters c ON c.person_id = p.id WHERE p.id=?1 AND c.id=?2",
            params![person_id, cluster_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)),
        )
        .optional()
        .map_err(|e| format!("查询人物详情失败：{e}"))?;
    let Some((pid, kind, raw_name, cid, hits, first_seen, last_seen, best_raw, avatar_locked)) = row else {
        return Err(format!("人物簇不属于该人物或不存在（person_id={person_id}，cluster_id={cluster_id}）"));
    };

    // 先一次性加载 outbox 的 snapshot_path → 最近事件 id 映射，避免 N+1 全表扫
    let mut event_map: HashMap<String, i64> = HashMap::new();
    let outbox_path = state.outbox_db();
    if outbox_path.is_file() {
        if let Ok(oc) = Connection::open_with_flags(&outbox_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            let _ = oc.busy_timeout(Duration::from_millis(5000));
            if let Ok(mut stmt) = oc.prepare("SELECT id, snapshot_path FROM events WHERE snapshot_path IS NOT NULL ORDER BY ts_ms DESC, id DESC") {
                if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
                    for r in rows.flatten() {
                        let key = norm_path_key(&r.1);
                        if !key.is_empty() {
                            event_map.entry(key).or_insert(r.0);
                        }
                    }
                }
            }
        }
    }

    // 按归一化路径去重（质量最高优先，其次时间最新、id 最新）
    let mut dedup: HashMap<String, (String, f32, String, i64)> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT face_path, quality, source, created_at FROM embeddings WHERE cluster_id=?1 AND face_path IS NOT NULL ORDER BY quality DESC, created_at DESC, id DESC")
            .map_err(|e| format!("查询样本失败：{e}"))?;
        let rows = stmt
            .query_map(params![cid], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, f32>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| format!("读取样本失败：{e}"))?;
        for r in rows {
            let (fp, q, src, created) = r.map_err(|e| format!("读取样本失败：{e}"))?;
            let Some(fp) = fp.filter(|s| !s.trim().is_empty()) else { continue };
            let key = norm_path_key(&fp);
            if !dedup.contains_key(&key) {
                dedup.insert(key, (fp, q, src.unwrap_or_default(), created));
            }
        }
    }
    let sample_total = dedup.len();
    let mut list: Vec<(String, f32, String, i64)> = dedup.into_values().collect();
    list.sort_by(|a, b| {
        b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
            .then(b.3.cmp(&a.3))
            .then(a.0.cmp(&b.0))
    });

    let best_face_path: Option<String> = best_raw.as_deref().and_then(|s| state.safe_media(s));
    let best_norm = best_face_path.as_deref().map(norm_path_key);
    let samples: Vec<PersonSampleDto> = list
        .into_iter()
        .take(MAX_SAMPLES)
        .map(|(raw_fp, quality, source, created_at)| {
            let face_path = state.safe_media(&raw_fp).unwrap_or_else(|| raw_fp.clone());
            let event_id = event_map.get(&norm_path_key(&raw_fp)).copied();
            let is_best_face = best_norm.as_deref() == Some(norm_path_key(&face_path).as_str());
            PersonSampleDto { face_path, quality, source, created_at, is_best_face, event_id }
        })
        .collect();

    let cfg = load_config_with_root(&state.config_path, Some(&state.root)).unwrap_or_default();
    let tpl_path = template_path(state, &cfg);
    let file = load_template_file(&tpl_path).unwrap_or_default();
    let matched: Vec<&TemplateEntry> = match raw_name.as_ref() {
        Some(n) => file.templates.iter().filter(|t| t.name == *n).collect(),
        None => Vec::new(),
    };
    let template_count = matched.len();
    let template_kinds: Vec<String> = matched
        .iter()
        .map(|t| t.kind.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let display_name = raw_name
        .as_ref()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| "未标记人物".to_string());
    let kc = kind_category(&kind);
    Ok(PersonDetailDto {
        person_id: pid,
        cluster_id: cid,
        name: display_name,
        raw_name,
        kind,
        kind_category: kc,
        hits,
        first_seen,
        last_seen,
        best_face_path,
        avatar_locked,
        sample_total,
        samples,
        template_count,
        template_kinds,
    })
}

/// 无人物簇的本人详情：直接读 owner 模板与 outbox 的 owner_enter 事件，绝不打开 vision.db。
pub fn get_owner_detail_impl(state: &AppState) -> Result<PersonDetailDto, String> {
    let cfg = load_config_with_root(&state.config_path, Some(&state.root)).unwrap_or_default();
    let tpl_path = template_path(state, &cfg);
    let file = load_template_file(&tpl_path).unwrap_or_default();
    let owner_name = file
        .templates
        .iter()
        .find(|t| t.kind == "owner")
        .map(|t| t.name.clone())
        .ok_or_else(|| "本人尚未注册识别模板".to_string())?;
    let matched: Vec<&TemplateEntry> = file
        .templates
        .iter()
        .filter(|t| t.kind == "owner" && t.name == owner_name)
        .collect();
    let template_count = matched.len();
    let template_kinds: Vec<String> = matched
        .iter()
        .map(|t| t.kind.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let mut hits = 0i64;
    let mut first_seen = 0i64;
    let mut last_seen = 0i64;
    let mut all_samples: Vec<PersonSampleDto> = Vec::new();
    let outbox_path = state.outbox_db();
    if outbox_path.is_file() {
        let conn = Connection::open_with_flags(&outbox_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("打开事件库失败：{e}"))?;
        conn.busy_timeout(Duration::from_millis(2000))
            .map_err(|e| format!("设置事件库超时失败：{e}"))?;
        let (c, f, l): (i64, i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(MIN(ts_ms),0), COALESCE(MAX(ts_ms),0) FROM events WHERE kind = 'owner_enter'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| format!("查询本人事件统计失败：{e}"))?;
        hits = c;
        first_seen = f;
        last_seen = l;

        let mut rows_out = Vec::new();
        {
            let mut stmt = conn
                .prepare("SELECT id, ts_ms, snapshot_path FROM events WHERE kind = 'owner_enter' AND snapshot_path IS NOT NULL ORDER BY ts_ms DESC, id DESC")
                .map_err(|e| format!("查询本人抓拍事件失败：{e}"))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))
                .map_err(|e| format!("读取本人抓拍事件失败：{e}"))?;
            for r in rows {
                rows_out.push(r.map_err(|e| format!("读取本人抓拍事件失败：{e}"))?);
            }
        }
        let mut seen = std::collections::HashSet::new();
        for (event_id, ts_ms, raw) in rows_out {
            if !Path::new(&raw).is_file() {
                continue;
            }
            let Some(safe) = state.safe_media(&raw) else { continue };
            let key = norm_path_key(&raw);
            if !seen.insert(key) {
                continue;
            }
            all_samples.push(PersonSampleDto {
                face_path: safe,
                quality: 0.0,
                source: "本人事件抓拍".to_string(),
                created_at: ts_ms,
                is_best_face: false,
                event_id: Some(event_id),
            });
        }
    }

    let sample_total = all_samples.len();
    all_samples.truncate(MAX_SAMPLES);
    let best_face_path = all_samples.first().map(|s| s.face_path.clone());
    Ok(PersonDetailDto {
        person_id: 0,
        cluster_id: 0,
        name: owner_name.clone(),
        raw_name: Some(owner_name),
        kind: "owner".to_string(),
        kind_category: "owner".to_string(),
        hits,
        first_seen,
        last_seen,
        best_face_path,
        avatar_locked: false,
        sample_total,
        samples: all_samples,
        template_count,
        template_kinds,
    })
}

pub fn set_person_avatar_impl(
    state: &AppState,
    person_id: i64,
    cluster_id: i64,
    face_path: &str,
    lock: bool,
) -> Result<PersonDetailDto, String> {
    let conn = open_vision_rw(state)?;
    let belongs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM clusters WHERE id=?1 AND person_id=?2",
            params![cluster_id, person_id],
            |r| r.get(0),
        )
        .map_err(|e| format!("校验人物簇失败：{e}"))?;
    if belongs == 0 {
        return Err(format!("人物簇不属于该人物（person_id={person_id}，cluster_id={cluster_id}）"));
    }
    let target_key = norm_path_key(face_path);
    if target_key.is_empty() {
        return Err("头像路径不能为空".into());
    }
    let mut found: Option<(String, f32)> = None;
    {
        let mut stmt = conn
            .prepare("SELECT face_path, quality FROM embeddings WHERE cluster_id=?1 AND face_path IS NOT NULL")
            .map_err(|e| format!("查询簇样本失败：{e}"))?;
        let rows = stmt
            .query_map(params![cluster_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f32>(1)?)))
            .map_err(|e| format!("读取簇样本失败：{e}"))?;
        for r in rows {
            let (p, q) = r.map_err(|e| format!("读取簇样本失败：{e}"))?;
            if norm_path_key(&p) == target_key {
                found = Some((p, q));
                break;
            }
        }
    }
    let Some((stored_path, q)) = found else {
        return Err("指定照片不是该人物簇的已有样本，不能设为头像".into());
    };
    let safe = state.safe_media(&stored_path).ok_or_else(|| "头像路径不在允许的媒体目录内".to_string())?;
    if !Path::new(&safe).is_file() {
        return Err("该照片文件已不存在，无法设为头像".into());
    }
    conn.execute(
        "UPDATE clusters SET best_face_path=?1, best_quality=?2, avatar_locked=?3 WHERE id=?4",
        params![safe, q, if lock { 1i64 } else { 0i64 }, cluster_id],
    )
    .map_err(|e| format!("更新头像失败：{e}"))?;
    drop(conn);
    get_person_detail_impl(state, person_id, cluster_id)
}

fn update_rules_checked<T>(
    state: &AppState,
    mutate: impl FnOnce(&[Value]) -> Result<(Vec<Value>, T), String>,
) -> Result<T, String> {
    update_voice_rules_local(&state.config_path, &state.root, mutate)
}

pub fn rename_person_impl(state: &AppState, person_id: i64, new_name: &str) -> Result<RenamePersonResult, String> {
    let new_name = validate_person_name(new_name)?;
    let app_cfg = load_config_with_root(&state.config_path, Some(&state.root))?;
    let vconn = open_vision_rw(state)?;

    let old_name: Option<String> = vconn
        .query_row("SELECT name FROM persons WHERE id=?1", params![person_id], |r| r.get(0))
        .optional()
        .map_err(|e| format!("查询人物失败：{e}"))?
        .ok_or_else(|| format!("未找到人物（person_id={person_id}）"))?;

    let dup: i64 = vconn
        .query_row("SELECT COUNT(*) FROM persons WHERE id<>?1 AND name=?2", params![person_id, new_name], |r| r.get(0))
        .map_err(|e| format!("检查重名失败：{e}"))?;
    if dup > 0 {
        return Err(format!("已存在同名人物「{new_name}」，如需归为同一人请使用「合并人物」"));
    }

    let vtx = vconn.unchecked_transaction().map_err(|e| format!("开启识别库事务失败：{e}"))?;
    vtx.execute("UPDATE persons SET name=?1 WHERE id=?2", params![new_name, person_id])
        .map_err(|e| format!("更新人物姓名失败：{e}"))?;

    let mut oconn = open_outbox_rw_if_exists(state)?;
    let otx = match oconn.as_mut() {
        Some(c) => Some(c.unchecked_transaction().map_err(|e| format!("开启事件库事务失败：{e}"))?),
        None => None,
    };
    let updated_events = match otx.as_ref() {
        Some(tx) => tx
            .execute(
                "UPDATE events SET name=?1 WHERE person_id=?2 OR (?3 IS NOT NULL AND person_id IS NULL AND name=?3)",
                params![new_name, person_id, old_name],
            )
            .map_err(|e| format!("更新历史事件姓名失败：{e}"))?,
        None => 0,
    };

    let tpl_path = template_path(state, &app_cfg);
    let tpl_backup: Option<Vec<u8>> = fs::read(&tpl_path).ok();
    let mut file = load_template_file(&tpl_path)?;
    let mut updated_templates = 0usize;
    if let Some(old) = old_name.as_deref() {
        for t in &mut file.templates {
            if t.name == old {
                t.name = new_name.clone();
                updated_templates += 1;
            }
        }
    }
    save_template_file(&tpl_path, &file)?; // 失败时 vtx/otx drop 自动回滚

    let migrated_voice_rules = match update_rules_checked(state, |raw_rules| {
        let (new_rules, migrated) = match old_name.as_deref() {
            Some(old) => migrate_rules_for_rename(raw_rules, old, &new_name),
            None => (raw_rules.to_vec(), 0),
        };
        Ok((new_rules, migrated))
    }) {
        Ok(m) => m,
        Err(e) => {
            restore_template_bytes(&tpl_path, &tpl_backup);
            return Err(e);
        }
    };

    if let Some(tx) = otx {
        tx.commit().map_err(|e| format!("提交事件库事务失败：{e}"))?;
    }
    vtx.commit().map_err(|e| format!("提交识别库事务失败：{e}"))?;

    Ok(RenamePersonResult {
        person_id,
        name: new_name,
        updated_templates,
        updated_events,
        migrated_voice_rules,
    })
}

/// 对目标 name 的模板按现有 cos≥0.95 去重与每身份 24 条上限截断（其它名字条目不动）。
pub fn dedup_cap_target_templates(templates: Vec<TemplateEntry>, target_name: &str) -> Vec<TemplateEntry> {
    let mut kept_embs = Vec::new();
    let mut kept_n = 0usize;
    let mut out = Vec::with_capacity(templates.len());
    for t in templates {
        if t.name == target_name {
            if kept_n >= TEMPLATE_CAP_PER_IDENTITY {
                continue;
            }
            let e = entry_embedding(&t);
            if kept_embs.iter().any(|k: &rw_vision::Embedding| k.cosine(&e) >= TEMPLATE_DEDUP_COS) {
                continue;
            }
            kept_embs.push(e);
            kept_n += 1;
        }
        out.push(t);
    }
    out
}

pub fn merge_person_impl(
    state: &AppState,
    source_person_id: i64,
    source_cluster_id: i64,
    target_person_id: i64,
    target_cluster_id: i64,
) -> Result<MergePersonResult, String> {
    if source_person_id == target_person_id || source_cluster_id == target_cluster_id {
        return Err("源人物与目标人物不能相同".into());
    }
    let app_cfg = load_config_with_root(&state.config_path, Some(&state.root))?;
    let vconn = open_vision_rw(state)?;

    let src_info: Option<(String, Option<String>)> = vconn
        .query_row("SELECT kind, name FROM persons WHERE id=?1", params![source_person_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(|e| format!("查询源人物失败：{e}"))?;
    let Some((_src_kind, source_name)) = src_info else {
        return Err("源人物不存在".into());
    };
    let dst_info: Option<(String, Option<String>)> = vconn
        .query_row(
            "SELECT p.kind, p.name FROM persons p JOIN clusters c ON c.person_id=p.id WHERE p.id=?1 AND c.id=?2",
            params![target_person_id, target_cluster_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| format!("查询目标人物失败：{e}"))?;
    let Some((target_kind, target_name_opt)) = dst_info else {
        return Err("目标人物或目标簇不存在或不匹配".into());
    };
    let src_cluster_ok: i64 = vconn
        .query_row(
            "SELECT COUNT(*) FROM clusters WHERE id=?1 AND person_id=?2",
            params![source_cluster_id, source_person_id],
            |r| r.get(0),
        )
        .map_err(|e| format!("校验源簇失败：{e}"))?;
    if src_cluster_ok == 0 {
        return Err("源人物簇不属于源人物".into());
    }

    if matches!(target_kind.as_str(), "ignored" | "blocked") {
        return Err("不能合并到已忽略或已拉黑的人物".into());
    }
    let target_display_name = match target_name_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(n) => n.to_string(),
        None => return Err("目标人物尚未标记命名，请先对目标人物「标记身份」命名后再合并".into()),
    };
    if !matches!(target_kind.as_str(), "owner" | "family" | "guest" | "known") {
        return Err(format!("合并目标需为已标记身份的人物（本人/家人/访客/熟人），当前 kind={target_kind}"));
    }
    // 模板 kind 与语音规则 kind 保持目标 DB 真实 kind，不洗成 known
    let target_tpl_kind = target_kind.clone();
    let target_voice_kind = target_kind.clone();

    // 在删除源簇之前先查出源人物全部 cluster_id（供语音规则清理与事件归属迁移）
    let src_cluster_ids: Vec<i64> = {
        let mut stmt = vconn
            .prepare("SELECT id FROM clusters WHERE person_id=?1 ORDER BY id")
            .map_err(|e| format!("查询源簇列表失败：{e}"))?;
        let rows = stmt.query_map(params![source_person_id], |r| r.get::<_, i64>(0)).map_err(|e| format!("读取源簇失败：{e}"))?;
        let mut v = Vec::new();
        for r in rows {
            v.push(r.map_err(|e| format!("读取源簇失败：{e}"))?);
        }
        v
    };

    let vtx = vconn.unchecked_transaction().map_err(|e| format!("开启识别库事务失败：{e}"))?;
    let moved_embeddings = merge_person_into(&vtx, source_person_id, source_cluster_id, target_person_id, target_cluster_id)?;

    let mut oconn = open_outbox_rw_if_exists(state)?;
    let otx = match oconn.as_mut() {
        Some(c) => Some(c.unchecked_transaction().map_err(|e| format!("开启事件库事务失败：{e}"))?),
        None => None,
    };
    let updated_events = match otx.as_ref() {
        Some(tx) => {
            // 单条参数化 UPDATE + OR 条件：重叠命中的同一事件行只计一次 changes，且全部值走 ?N 参数绑定
            let mut sql = String::from("UPDATE events SET person_id=?1, cluster_id=?2, name=?3 WHERE person_id=?4");
            let mut binds: Vec<rusqlite::types::Value> = vec![
                target_person_id.into(),
                target_cluster_id.into(),
                target_display_name.clone().into(),
                source_person_id.into(),
            ];
            if !src_cluster_ids.is_empty() {
                let mut ph = Vec::with_capacity(src_cluster_ids.len());
                for cid in &src_cluster_ids {
                    binds.push((*cid).into());
                    ph.push(format!("?{}", binds.len()));
                }
                sql.push_str(&format!(" OR cluster_id IN ({})", ph.join(", ")));
            }
            if let Some(sn) = source_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                binds.push(sn.to_string().into());
                sql.push_str(&format!(" OR (person_id IS NULL AND name=?{})", binds.len()));
            }
            tx.execute(&sql, rusqlite::params_from_iter(binds))
                .map_err(|e| format!("迁移历史事件归属失败：{e}"))?
        }
        None => 0,
    };

    let tpl_path = template_path(state, &app_cfg);
    let tpl_backup: Option<Vec<u8>> = fs::read(&tpl_path).ok();
    let file = load_template_file(&tpl_path)?;
    // 先目标既有模板（保持相对顺序），再源改名模板，避免源条目挤占 24 上限
    let mut existing_target: Vec<TemplateEntry> = Vec::new();
    let mut source_mapped: Vec<TemplateEntry> = Vec::new();
    let mut other_templates: Vec<TemplateEntry> = Vec::new();
    let mut merged_templates = 0usize;
    for mut item in file.templates.into_iter() {
        let is_target_existing = item.person_id == Some(target_person_id)
            || (item.person_id.is_none() && item.name == target_display_name);
        if is_target_existing {
            item.person_id = Some(target_person_id);
            item.kind = target_tpl_kind.clone();
            existing_target.push(item);
            continue;
        }
        let is_source = item.person_id == Some(source_person_id)
            || (item.person_id.is_none()
                && source_name.as_deref().map(|sn| !sn.trim().is_empty() && item.name == sn).unwrap_or(false));
        if is_source {
            item.name = target_display_name.clone();
            item.kind = target_tpl_kind.clone();
            item.person_id = Some(target_person_id);
            item.cluster_id = Some(target_cluster_id);
            merged_templates += 1;
            source_mapped.push(item);
        } else {
            other_templates.push(item);
        }
    }
    let mut candidates = existing_target;
    candidates.extend(source_mapped);
    let kept_target = dedup_cap_target_templates(candidates, &target_display_name);
    other_templates.extend(kept_target);
    save_template_file(&tpl_path, &TemplateFile { templates: other_templates })?;

    if let Err(e) = update_rules_checked(state, |raw_rules| {
        let after_name = match source_name.as_deref() {
            Some(sn) => migrate_rules_for_merge(raw_rules, sn, &target_display_name, &target_voice_kind),
            None => raw_rules.to_vec(),
        };
        let new_rules = migrate_source_cluster_rules_to_target(
            &after_name, &src_cluster_ids, &target_display_name, &target_voice_kind,
        );
        Ok((new_rules, ()))
    }) {
        restore_template_bytes(&tpl_path, &tpl_backup);
        return Err(e);
    }

    if let Some(tx) = otx {
        tx.commit().map_err(|e| format!("提交事件库事务失败：{e}"))?;
    }
    vtx.commit().map_err(|e| format!("提交识别库事务失败：{e}"))?;

    Ok(MergePersonResult {
        target_person_id,
        target_cluster_id,
        moved_embeddings,
        merged_templates,
        updated_events,
    })
}

pub fn get_person_voice_rule_impl(
    state: &AppState,
    name: Option<String>,
    kind: String,
    cluster_id: Option<i64>,
) -> Result<PersonVoiceRuleView, String> {
    let app = load_config_with_root(&state.config_path, Some(&state.root))?;
    build_voice_rule_view(&app, name.as_deref(), &kind, cluster_id)
}

pub fn save_person_voice_rule_impl(
    state: &AppState,
    name: Option<String>,
    kind: String,
    cluster_id: Option<i64>,
    text: String,
    cooldown_seconds: Option<u64>,
    enabled: bool,
    remove: bool,
) -> Result<PersonVoiceRuleView, String> {
    if text.chars().count() > 200 {
        return Err("语音文案不能超过 200 个字符".into());
    }
    if text.chars().any(|c| c.is_control()) {
        return Err("语音文案不能包含控制字符".into());
    }
    if cooldown_seconds.map(|c| c > 3600).unwrap_or(false) {
        return Err("冷却秒数须在 0..=3600 之间".into());
    }
    let sel = build_selector(name.as_deref(), &kind, cluster_id)?;
    update_rules_checked(state, |current| {
        let mut raw = current.to_vec();
        upsert_or_remove_raw_rule(&mut raw, &sel, &text, cooldown_seconds, enabled, remove);
        Ok((raw, ()))
    })?;
    // 写后重新 load AppConfig 验证可解析且 voice.rules 有效
    let reloaded = load_config_with_root(&state.config_path, Some(&state.root))
        .map_err(|e| format!("保存后重载配置失败：{e}"))?;
    build_voice_rule_view(&reloaded, name.as_deref(), &kind, cluster_id)
}

/// `mark_person` 命名成功后顺带迁移临时 cluster_id 规则；调用方只 warn 不阻塞主流程。
pub fn migrate_cluster_voice_rule_after_mark(
    state: &AppState,
    cluster_id: i64,
    name: &str,
    kind: &str,
) -> Result<usize, String> {
    let app = load_config_with_root(&state.config_path, Some(&state.root))?;
    let raw = raw_rules_from_app(&app);
    let has_cluster = raw.iter().any(|v| {
        v.get("cluster_id").and_then(|x| x.as_i64()) == Some(cluster_id)
    });
    if !has_cluster {
        return Ok(0);
    }
    update_rules_checked(state, |current| {
        let (new_rules, migrated) = migrate_cluster_rule_for_name(current, cluster_id, name, kind);
        Ok((new_rules, migrated))
    })
}

pub fn preview_voice_impl<F>(state: &AppState, text: &str, runner: F) -> Result<String, String>
where
    F: FnOnce(&Path, &[String], Duration) -> Result<ToolOutput, String>,
{
    let n = text.chars().count();
    if n == 0 || n > 200 || text.trim().is_empty() {
        return Err("试听文案长度须为 1..=200 个字符".into());
    }
    if text.chars().any(|c| c.is_control()) {
        return Err("试听文案不能包含控制字符".into());
    }
    let exe = resolve_tool(state, "rw-aux-cli.exe")
        .ok_or_else(|| "找不到 rw-aux-cli.exe，无法试听（请确认工具与主程序同目录）".to_string())?;
    let args = vec![
        "say".to_string(),
        "--text".to_string(),
        text.to_string(),
        "--root".to_string(),
        state.root.to_string_lossy().to_string(),
        "--json".to_string(),
        "--force".to_string(),
    ];
    let out = runner(&exe, &args, Duration::from_secs(30))?;
    if out.code != 0 {
        let detail = if out.stderr.trim().is_empty() { out.stdout.trim() } else { out.stderr.trim() };
        return Err(format!("试听失败（exit={}）：{detail}", out.code));
    }
    Ok(format!("试听播放完成：{text}"))
}

pub fn preview_voice_with_tool(state: &AppState, text: &str) -> Result<String, String> {
    preview_voice_impl(state, text, |exe, args, timeout| run_tool(exe, args, timeout))
}
