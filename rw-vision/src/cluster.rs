//! 陌生人聚类（SQLite）：代表向量 max-cosine 归并 + 质量加权质心 + 事件去重 + 3 次提醒一次
use std::path::Path;
use std::time::Duration;
use rusqlite::{params, Connection, OptionalExtension};
use crate::matcher::{Embedding, EMBED_DIM};

pub const MAX_REPS: usize = 8;

#[derive(Debug, Clone)]
pub struct ClusterConfig {
    pub cluster_threshold: f32,
    pub prompt_after_hits: u32,
    pub hit_dedup_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ObserveMeta {
    pub quality: f32,
    pub source: String,
    pub face_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ClusterUpdate {
    pub cluster_id: i64,
    pub person_id: i64,
    pub created: bool,
    pub counted: bool,
    pub hits: u32,
    pub prompt: bool,
    pub score: f32,
}

#[derive(Debug, Clone)]
pub struct ClusterInfo {
    pub cluster_id: i64,
    pub person_id: i64,
    pub kind: String,
    pub name: Option<String>,
    pub centroid: Embedding,
    pub best_face_path: Option<String>,
    pub first_seen: i64,
    pub last_seen: i64,
    pub hits: u32,
    pub prompted_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct EmbeddingRecord {
    pub id: i64,
    pub person_id: i64,
    pub cluster_id: Option<i64>,
    pub embedding: Embedding,
    pub source: Option<String>,
    pub quality: f32,
    pub face_path: Option<String>,
    pub created_at: i64,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS persons(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  kind TEXT NOT NULL,
  name TEXT,
  created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS clusters(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  person_id INTEGER NOT NULL,
  centroid BLOB NOT NULL,
  best_face_path TEXT,
  best_quality REAL NOT NULL DEFAULT 0,
  first_seen INTEGER NOT NULL,
  last_seen INTEGER NOT NULL,
  hits INTEGER NOT NULL DEFAULT 0,
  last_hit_at INTEGER,
  prompted_at INTEGER,
  avatar_locked INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS cluster_reps(
  cluster_id INTEGER NOT NULL,
  idx INTEGER NOT NULL,
  vec BLOB NOT NULL,
  quality REAL NOT NULL,
  PRIMARY KEY(cluster_id, idx)
);
CREATE TABLE IF NOT EXISTS embeddings(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  person_id INTEGER NOT NULL,
  cluster_id INTEGER,
  vec BLOB NOT NULL,
  source TEXT,
  quality REAL NOT NULL DEFAULT 0,
  face_path TEXT,
  created_at INTEGER NOT NULL
);
"#;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 幂等检查并补齐 `clusters.avatar_locked` 列（老库无损迁移）。
pub fn ensure_avatar_schema(conn: &Connection) -> Result<(), String> {
    let (found_table, has_col): (bool, bool) = {
        let mut stmt = conn.prepare("PRAGMA table_info(clusters)").map_err(e2s)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(e2s)?;
        let mut found = false;
        let mut has = false;
        for r in rows {
            found = true;
            if r.map_err(e2s)? == "avatar_locked" {
                has = true;
            }
        }
        (found, has)
    };
    if found_table && !has_col {
        conn.execute_batch("ALTER TABLE clusters ADD COLUMN avatar_locked INTEGER NOT NULL DEFAULT 0")
            .map_err(e2s)?;
    }
    Ok(())
}

/// 在指定连接（或事务）内把源人物（含其全部源簇）合并进目标人物的目标簇。
/// 先迁 embeddings 再删源 reps/clusters，最后仅在源 person 无残留簇时删源 person。
/// 返回迁移的 embeddings 行数。跨库（outbox/templates）由调用方统一协调事务。
pub fn merge_person_into(
    conn: &Connection,
    source_person_id: i64,
    source_cluster_id: i64,
    target_person_id: i64,
    target_cluster_id: i64,
) -> Result<usize, String> {
    ensure_avatar_schema(conn)?;
    if source_person_id == target_person_id || source_cluster_id == target_cluster_id {
        return Err("源人物与目标人物不能相同".into());
    }
    let (dst_face, dst_q, _dst_lock, dst_hits, dst_first, dst_last, dst_hit_at): (Option<String>, f32, bool, i64, i64, i64, Option<i64>) = conn
        .query_row(
            "SELECT best_face_path, best_quality, avatar_locked, hits, first_seen, last_seen, last_hit_at FROM clusters WHERE id=?1 AND person_id=?2",
            params![target_cluster_id, target_person_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .optional()
        .map_err(e2s)?
        .ok_or_else(|| "目标人物簇不存在或不属于目标人物".to_string())?;

    let src_rows: Vec<(i64, Option<String>, f32, i64, i64, i64, Option<i64>)> = {
        let mut stmt = conn
            .prepare("SELECT id, best_face_path, best_quality, hits, first_seen, last_seen, last_hit_at FROM clusters WHERE person_id=?1")
            .map_err(e2s)?;
        let rows = stmt
            .query_map(params![source_person_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
            })
            .map_err(e2s)?;
        let mut v = Vec::new();
        for r in rows {
            v.push(r.map_err(e2s)?);
        }
        v
    };
    if !src_rows.iter().any(|r| r.0 == source_cluster_id) {
        return Err("源人物簇不存在或不属于源人物".into());
    }

    let mut src_hits = 0i64;
    let mut first_seen = dst_first;
    let mut last_seen = dst_last;
    let mut last_hit_at = dst_hit_at;
    let mut src_best: Option<(String, f32)> = None;
    for r in &src_rows {
        src_hits += r.3;
        first_seen = first_seen.min(r.4);
        last_seen = last_seen.max(r.5);
        if let Some(t) = r.6 {
            last_hit_at = Some(last_hit_at.map(|cur| cur.max(t)).unwrap_or(t));
        }
        if let Some(p) = r.1.as_ref().filter(|p| !p.trim().is_empty()) {
            if src_best.as_ref().map(|b| r.2 > b.1).unwrap_or(true) {
                src_best = Some((p.clone(), r.2));
            }
        }
    }
    let (best_face, best_q) = match dst_face.as_ref().filter(|p| !p.trim().is_empty()) {
        Some(_) => (dst_face.clone(), dst_q),
        None => match src_best {
            Some((p, q)) => (Some(p), q),
            None => (dst_face.clone(), dst_q),
        },
    };
    let new_hits = dst_hits + src_hits;

    let moved = conn
        .execute(
            "UPDATE embeddings SET person_id=?1, cluster_id=?2 \
             WHERE person_id=?3 OR cluster_id IN (SELECT id FROM clusters WHERE person_id=?3)",
            params![target_person_id, target_cluster_id, source_person_id],
        )
        .map_err(e2s)?;

    let mut reps: Vec<(Embedding, f32)> = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT vec, quality FROM embeddings WHERE cluster_id=?1 ORDER BY quality DESC, created_at DESC, id ASC")
            .map_err(e2s)?;
        let rows = stmt
            .query_map(params![target_cluster_id], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, f32>(1)?)))
            .map_err(e2s)?;
        for r in rows {
            let (b, q) = r.map_err(e2s)?;
            let e = blob_to_emb(&b);
            if reps.iter().any(|(cur, _)| cur.cosine(&e) > 0.999) {
                continue;
            }
            reps.push((e, q));
            if reps.len() >= MAX_REPS {
                break;
            }
        }
    }
    if reps.is_empty() {
        if let Some(cb) = conn
            .query_row("SELECT centroid FROM clusters WHERE id=?1", params![target_cluster_id], |r| r.get::<_, Vec<u8>>(0))
            .optional()
            .map_err(e2s)?
        {
            reps.push((blob_to_emb(&cb), 0.5));
        }
    }
    let centroid = StrangerIndex::recompute_centroid(&reps);
    conn.execute("DELETE FROM cluster_reps WHERE cluster_id=?1", params![target_cluster_id]).map_err(e2s)?;
    for (i, (rv, rq)) in reps.iter().enumerate() {
        conn.execute(
            "INSERT INTO cluster_reps(cluster_id, idx, vec, quality) VALUES(?1, ?2, ?3, ?4)",
            params![target_cluster_id, i as i64, vec_to_blob(rv), rq],
        )
        .map_err(e2s)?;
    }
    conn.execute(
        "UPDATE clusters SET centroid=?1, best_quality=?2, best_face_path=?3, hits=?4, first_seen=?5, last_seen=?6, last_hit_at=?7 WHERE id=?8",
        params![vec_to_blob(&centroid), best_q, best_face, new_hits, first_seen, last_seen, last_hit_at, target_cluster_id],
    )
    .map_err(e2s)?;

    for r in &src_rows {
        conn.execute("DELETE FROM cluster_reps WHERE cluster_id=?1", params![r.0]).map_err(e2s)?;
        conn.execute("DELETE FROM clusters WHERE id=?1", params![r.0]).map_err(e2s)?;
    }
    let remaining_src: i64 = conn
        .query_row("SELECT COUNT(*) FROM clusters WHERE person_id=?1", params![source_person_id], |r| r.get(0))
        .map_err(e2s)?;
    if remaining_src == 0 {
        conn.execute("DELETE FROM persons WHERE id=?1", params![source_person_id]).map_err(e2s)?;
    }
    Ok(moved)
}

fn vec_to_blob(e: &Embedding) -> Vec<u8> {
    let mut b = Vec::with_capacity(EMBED_DIM * 4);
    for x in e.0.iter() {
        b.extend_from_slice(&x.to_le_bytes());
    }
    b
}

fn blob_to_emb(b: &[u8]) -> Embedding {
    let mut v = [0f32; EMBED_DIM];
    let n = (b.len() / 4).min(EMBED_DIM);
    for i in 0..n {
        let mut a = [0u8; 4];
        a.copy_from_slice(&b[i * 4..i * 4 + 4]);
        v[i] = f32::from_le_bytes(a);
    }
    Embedding(v)
}

pub struct StrangerIndex {
    conn: Connection,
    cfg: ClusterConfig,
}

impl StrangerIndex {
    fn init(conn: Connection, cfg: ClusterConfig) -> Result<Self, String> {
        conn.busy_timeout(Duration::from_secs(5)).map_err(e2s)?;
        conn.execute_batch(SCHEMA).map_err(e2s)?;
        ensure_avatar_schema(&conn)?;
        Ok(Self { conn, cfg })
    }

    pub fn open(path: &Path, cfg: ClusterConfig) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(e2s)?;
            }
        }
        let conn = Connection::open(path).map_err(e2s)?;
        Self::init(conn, cfg)
    }

    pub fn open_in_memory(cfg: ClusterConfig) -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(e2s)?;
        Self::init(conn, cfg)
    }

    fn load_reps(&self, cluster_id: i64) -> Result<Vec<(Embedding, f32)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT vec, quality FROM cluster_reps WHERE cluster_id=?1 ORDER BY idx")
            .map_err(e2s)?;
        let rows = stmt
            .query_map(params![cluster_id], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, f32>(1)?)))
            .map_err(e2s)?;
        let mut out = Vec::new();
        for r in rows {
            let (b, q) = r.map_err(e2s)?;
            out.push((blob_to_emb(&b), q));
        }
        Ok(out)
    }

    fn recompute_centroid(reps: &[(Embedding, f32)]) -> Embedding {
        let mut c = [0f32; EMBED_DIM];
        for (e, q) in reps {
            let w = if q.is_finite() { q.max(0.01) } else { 0.01 };
            for i in 0..EMBED_DIM {
                c[i] += e.0[i] * w;
            }
        }
        Embedding(c).l2_normalized()
    }

    fn store_reps(&self, cluster_id: i64, reps: &[(Embedding, f32)]) -> Result<(), String> {
        Self::store_reps_on(&self.conn, cluster_id, reps)
    }

    fn store_reps_on(conn: &Connection, cluster_id: i64, reps: &[(Embedding, f32)]) -> Result<(), String> {
        conn.execute("DELETE FROM cluster_reps WHERE cluster_id=?1", params![cluster_id])
            .map_err(e2s)?;
        for (i, (rv, rq)) in reps.iter().enumerate() {
            conn.execute(
                "INSERT INTO cluster_reps(cluster_id, idx, vec, quality) VALUES(?1, ?2, ?3, ?4)",
                params![cluster_id, i as i64, vec_to_blob(rv), rq],
            )
            .map_err(e2s)?;
        }
        Ok(())
    }

    fn insert_embedding(
        &self,
        person_id: i64,
        cluster_id: Option<i64>,
        emb: &Embedding,
        meta: &ObserveMeta,
        now_ms: i64,
    ) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO embeddings(person_id, cluster_id, vec, source, quality, face_path, created_at) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![person_id, cluster_id, vec_to_blob(emb), meta.source, meta.quality, meta.face_path, now_ms],
            )
            .map_err(e2s)?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn observe(&mut self, emb: &Embedding, meta: ObserveMeta, now_ms: i64) -> Result<ClusterUpdate, String> {
        let e = emb.l2_normalized();
        let face_path = meta.face_path.clone();
        let quality = if meta.quality.is_finite() { meta.quality } else { 0.0 };

        // 候选簇：stranger / ignored / blocked 仍参与归并；known/owner 不参与（由模板匹配承接）
        let candidates: Vec<(i64, i64, String, Vec<u8>, u32, Option<i64>, Option<i64>, f32, Option<String>)> = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT c.id, c.person_id, p.kind, c.centroid, c.hits, c.last_hit_at, c.prompted_at, c.best_quality, c.best_face_path
                     FROM clusters c JOIN persons p ON p.id = c.person_id
                     WHERE p.kind IN ('stranger','ignored','blocked')",
                )
                .map_err(e2s)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                        r.get::<_, u32>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                        r.get::<_, f32>(7)?,
                        r.get::<_, Option<String>>(8)?,
                    ))
                })
                .map_err(e2s)?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r.map_err(e2s)?);
            }
            v
        };

        let mut best: Option<(i64, i64, String, f32, u32, Option<i64>, Option<i64>, f32, Option<String>)> = None;
        for (cid, pid, kind, cent_blob, hits, last_hit, prompted, best_q, best_path) in candidates {
            let mut score = blob_to_emb(&cent_blob).cosine(&e);
            for (rb, _) in self.load_reps(cid)? {
                let s = rb.cosine(&e);
                if s > score {
                    score = s;
                }
            }
            if score >= self.cfg.cluster_threshold && best.as_ref().map(|b| score > b.3).unwrap_or(true) {
                best = Some((cid, pid, kind, score, hits, last_hit, prompted, best_q, best_path));
            }
        }

        match best {
            Some((cid, pid, kind, score, hits, last_hit, prompted, best_q, best_path)) => {
                let mut reps = self.load_reps(cid)?;
                let dup = reps.iter().any(|(r, _)| r.cosine(&e) > 0.999);
                if !dup {
                    if reps.len() < MAX_REPS {
                        reps.push((e.clone(), quality));
                    } else if let Some((wi, _)) = reps
                        .iter()
                        .enumerate()
                        .min_by(|a, b| a.1 .1.partial_cmp(&b.1 .1).unwrap_or(std::cmp::Ordering::Equal))
                    {
                        if quality > reps[wi].1 {
                            reps[wi] = (e.clone(), quality);
                        }
                    }
                }
                let counted = match last_hit {
                    Some(t) => now_ms - t >= self.cfg.hit_dedup_ms,
                    None => true,
                };
                let new_hits = if counted { hits + 1 } else { hits };
                let new_last = if counted { Some(now_ms) } else { last_hit };
                let mut prompt = false;
                let mut new_prompted = prompted;
                if counted
                    && kind == "stranger"
                    && new_hits >= self.cfg.prompt_after_hits
                    && new_prompted.is_none()
                {
                    new_prompted = Some(now_ms);
                    prompt = true;
                }
                let centroid = Self::recompute_centroid(&reps);
                let avatar_locked: bool = self
                    .conn
                    .query_row("SELECT avatar_locked FROM clusters WHERE id=?1", params![cid], |r| r.get(0))
                    .unwrap_or(false);
                let (best_q2, best_path2) = if best_path.is_none() && face_path.is_some() {
                    (quality, face_path.clone())
                } else if !avatar_locked && quality > best_q {
                    (quality, face_path.clone().or(best_path.clone()))
                } else {
                    (best_q, best_path.clone())
                };
                self.store_reps(cid, &reps)?;
                self.conn
                    .execute(
                        "UPDATE clusters SET centroid=?1, hits=?2, last_hit_at=?3, last_seen=?4, prompted_at=?5, best_quality=?6, best_face_path=?7 WHERE id=?8",
                        params![vec_to_blob(&centroid), new_hits, new_last, now_ms, new_prompted, best_q2, best_path2, cid],
                    )
                    .map_err(e2s)?;
                self.insert_embedding(pid, Some(cid), &e, &meta, now_ms)?;
                Ok(ClusterUpdate {
                    cluster_id: cid,
                    person_id: pid,
                    created: false,
                    counted,
                    hits: new_hits,
                    prompt,
                    score,
                })
            }
            None => {
                self.conn
                    .execute("INSERT INTO persons(kind, name, created_at) VALUES('stranger', NULL, ?1)", params![now_ms])
                    .map_err(e2s)?;
                let pid = self.conn.last_insert_rowid();
                self.conn
                    .execute(
                        "INSERT INTO clusters(person_id, centroid, best_face_path, best_quality, first_seen, last_seen, hits, last_hit_at, prompted_at)
                         VALUES(?1, ?2, ?3, ?4, ?5, ?5, 1, ?5, NULL)",
                        params![pid, vec_to_blob(&e), face_path, quality, now_ms],
                    )
                    .map_err(e2s)?;
                let cid = self.conn.last_insert_rowid();
                self.store_reps(cid, &[(e.clone(), quality)])?;
                self.insert_embedding(pid, Some(cid), &e, &meta, now_ms)?;
                let prompt = 1 >= self.cfg.prompt_after_hits;
                if prompt {
                    self.conn
                        .execute("UPDATE clusters SET prompted_at=?1 WHERE id=?2", params![now_ms, cid])
                        .map_err(e2s)?;
                }
                Ok(ClusterUpdate {
                    cluster_id: cid,
                    person_id: pid,
                    created: true,
                    counted: true,
                    hits: 1,
                    prompt,
                    score: 1.0,
                })
            }
        }
    }

    pub fn name_person(&mut self, person_id: i64, name: &str) -> Result<(), String> {
        self.name_person_as(person_id, "known", name)
    }

    /// 把人物置为指定身份（`owner` / `family` / `guest` / `known`）并写入称呼。
    pub fn name_person_as(&mut self, person_id: i64, kind: &str, name: &str) -> Result<(), String> {
        let k = match kind {
            "owner" => "owner",
            "family" => "family",
            "guest" => "guest",
            "known" => "known",
            other => return Err(format!("不支持的人物身份：{other}")),
        };
        let n = self
            .conn
            .execute("UPDATE persons SET kind=?1, name=?2 WHERE id=?3", params![k, name, person_id])
            .map_err(e2s)?;
        if n == 0 {
            return Err(format!("person {person_id} not found"));
        }
        Ok(())
    }

    pub fn ignore_person(&mut self, person_id: i64) -> Result<(), String> {
        let n = self
            .conn
            .execute("UPDATE persons SET kind='ignored' WHERE id=?1", params![person_id])
            .map_err(e2s)?;
        if n == 0 {
            return Err(format!("person {person_id} not found"));
        }
        Ok(())
    }

    pub fn block_person(&mut self, person_id: i64) -> Result<(), String> {
        let n = self
            .conn
            .execute("UPDATE persons SET kind='blocked' WHERE id=?1", params![person_id])
            .map_err(e2s)?;
        if n == 0 {
            return Err(format!("person {person_id} not found"));
        }
        Ok(())
    }

    pub fn split(&mut self, embedding_id: i64) -> Result<i64, String> {
        // 整个拆分在同一事务内完成：任一步失败整体回滚，不留部分迁移的 DB 状态或临时 person
        let tx = self.conn.unchecked_transaction().map_err(e2s)?;
        let row: Option<(i64, Option<i64>, Vec<u8>, f32, Option<String>, i64)> = tx
            .query_row(
                "SELECT person_id, cluster_id, vec, quality, face_path, created_at FROM embeddings WHERE id=?1",
                params![embedding_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()
            .map_err(e2s)?;
        let (old_pid, old_cid, vec_blob, quality, face_path, created_at) =
            row.ok_or_else(|| format!("embedding {embedding_id} not found"))?;
        let old_cid = old_cid.ok_or("embedding has no cluster")?;
        let emb = blob_to_emb(&vec_blob);

        tx.execute("INSERT INTO persons(kind, name, created_at) VALUES('stranger', NULL, ?1)", params![created_at])
            .map_err(e2s)?;
        let new_pid = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO clusters(person_id, centroid, best_face_path, best_quality, first_seen, last_seen, hits, last_hit_at, prompted_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?5, 1, ?5, NULL)",
            params![new_pid, vec_to_blob(&emb), face_path, quality, created_at],
        )
        .map_err(e2s)?;
        let new_cid = tx.last_insert_rowid();
        Self::store_reps_on(&tx, new_cid, &[(emb, quality)])?;
        tx.execute(
            "UPDATE embeddings SET cluster_id=?1, person_id=?2 WHERE id=?3",
            params![new_cid, new_pid, embedding_id],
        )
        .map_err(e2s)?;

        // 重建旧簇代表集与质心（排除已迁走的 embedding）
        let remaining: Vec<(Vec<u8>, f32, Option<String>)> = {
            let mut stmt = tx
                .prepare("SELECT vec, quality, face_path FROM embeddings WHERE cluster_id=?1 ORDER BY quality DESC, id ASC")
                .map_err(e2s)?;
            let rows = stmt
                .query_map(params![old_cid], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, f32>(1)?, r.get::<_, Option<String>>(2)?)))
                .map_err(e2s)?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r.map_err(e2s)?);
            }
            v
        };
        if remaining.is_empty() {
            Self::store_reps_on(&tx, old_cid, &[])?;
            tx.execute("DELETE FROM clusters WHERE id=?1", params![old_cid])
                .map_err(e2s)?;
            tx.execute(
                "DELETE FROM persons WHERE id=?1 AND NOT EXISTS (SELECT 1 FROM clusters WHERE person_id=?1)",
                params![old_pid],
            )
            .map_err(e2s)?;
        } else {
            let reps: Vec<(Embedding, f32)> = remaining
                .iter()
                .take(MAX_REPS)
                .map(|(b, q, _)| (blob_to_emb(b), *q))
                .collect();
            let centroid = Self::recompute_centroid(&reps);
            Self::store_reps_on(&tx, old_cid, &reps)?;
            let (cur_q, cur_path, locked): (f32, Option<String>, bool) = tx
                .query_row(
                    "SELECT best_quality, best_face_path, avatar_locked FROM clusters WHERE id=?1",
                    params![old_cid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap_or((0.0, None, false));
            let (best_q, best_path) = if locked && cur_path.is_some() {
                (cur_q, cur_path)
            } else {
                (remaining[0].1, remaining[0].2.clone())
            };
            tx.execute(
                "UPDATE clusters SET centroid=?1, best_quality=?2, best_face_path=?3 WHERE id=?4",
                params![vec_to_blob(&centroid), best_q, best_path, old_cid],
            )
            .map_err(e2s)?;
        }
        tx.commit().map_err(e2s)?;
        Ok(new_cid)
    }

    /// 删除 person 并级联清理其 clusters / cluster_reps / embeddings
    pub fn delete_person(&mut self, person_id: i64) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(e2s)?;
        tx.execute(
            "DELETE FROM cluster_reps WHERE cluster_id IN (SELECT id FROM clusters WHERE person_id=?1)",
            params![person_id],
        )
        .map_err(e2s)?;
        tx.execute(
            "DELETE FROM cluster_reps WHERE cluster_id IN (SELECT cluster_id FROM embeddings WHERE person_id=?1)",
            params![person_id],
        )
        .map_err(e2s)?;
        tx.execute("DELETE FROM embeddings WHERE person_id=?1", params![person_id])
            .map_err(e2s)?;
        tx.execute("DELETE FROM clusters WHERE person_id=?1", params![person_id])
            .map_err(e2s)?;
        tx.execute("DELETE FROM persons WHERE id=?1", params![person_id])
            .map_err(e2s)?;
        tx.commit().map_err(e2s)?;
        Ok(())
    }

    pub fn list_clusters(&self) -> Result<Vec<ClusterInfo>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.id, c.person_id, p.kind, p.name, c.centroid, c.best_face_path, c.first_seen, c.last_seen, c.hits, c.prompted_at
                 FROM clusters c JOIN persons p ON p.id = c.person_id ORDER BY c.id",
            )
            .map_err(e2s)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Vec<u8>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, u32>(8)?,
                    r.get::<_, Option<i64>>(9)?,
                ))
            })
            .map_err(e2s)?;
        let mut out = Vec::new();
        for r in rows {
            let (cluster_id, person_id, kind, name, centroid, best_face_path, first_seen, last_seen, hits, prompted_at) =
                r.map_err(e2s)?;
            out.push(ClusterInfo {
                cluster_id,
                person_id,
                kind,
                name,
                centroid: blob_to_emb(&centroid),
                best_face_path,
                first_seen,
                last_seen,
                hits,
                prompted_at,
            });
        }
        Ok(out)
    }

    pub fn embeddings_of(&self, cluster_id: i64) -> Result<Vec<EmbeddingRecord>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, person_id, cluster_id, vec, source, quality, face_path, created_at FROM embeddings WHERE cluster_id=?1 ORDER BY id")
            .map_err(e2s)?;
        let rows = stmt
            .query_map(params![cluster_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, f32>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, i64>(7)?,
                ))
            })
            .map_err(e2s)?;
        let mut out = Vec::new();
        for r in rows {
            let (id, person_id, cluster_id, vec, source, quality, face_path, created_at) = r.map_err(e2s)?;
            out.push(EmbeddingRecord {
                id,
                person_id,
                cluster_id,
                embedding: blob_to_emb(&vec),
                source,
                quality,
                face_path,
                created_at,
            });
        }
        Ok(out)
    }

    /// 合并人物（独立视觉库事务）；跨库原子协调请使用 `merge_person_into(conn, ...)`。
    pub fn merge_person_into(&mut self, source_person_id: i64, source_cluster_id: i64, target_person_id: i64, target_cluster_id: i64) -> Result<usize, String> {
        let tx = self.conn.transaction().map_err(e2s)?;
        let n = merge_person_into(&tx, source_person_id, source_cluster_id, target_person_id, target_cluster_id)?;
        tx.commit().map_err(e2s)?;
        Ok(n)
    }

    /// 把已忽略/已拉黑/已命名人物恢复为待辨认：person 级置 `kind='stranger', name=NULL`（不影响其它簇归属）。
    pub fn restore_person(&mut self, person_id: i64) -> Result<(), String> {
        let n = self
            .conn
            .execute("UPDATE persons SET kind='stranger', name=NULL WHERE id=?1", params![person_id])
            .map_err(e2s)?;
        if n == 0 {
            return Err(format!("person {person_id} not found"));
        }
        Ok(())
    }

    /// 查询 cluster 所属 person 的非空 trim 后名字；未命名或查询失败返回 None。
    pub fn person_name_by_cluster(&self, cluster_id: i64) -> Option<String> {
        self.conn
            .query_row(
                "SELECT p.name FROM persons p JOIN clusters c ON c.person_id = p.id WHERE c.id=?1",
                params![cluster_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
            .and_then(|s| {
                let t = s.trim().to_string();
                if t.is_empty() { None } else { Some(t) }
            })
    }

    pub fn person_kind(&self, person_id: i64) -> Option<String> {
        self.conn
            .query_row("SELECT kind FROM persons WHERE id=?1", params![person_id], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn test_cfg() -> ClusterConfig {
        ClusterConfig { cluster_threshold: 0.6, prompt_after_hits: 3, hit_dedup_ms: 1000 }
    }

    fn emb(dim: usize, extra: f32) -> Embedding {
        let mut e = Embedding([0.0; EMBED_DIM]);
        e.0[dim] = 1.0;
        if extra != 0.0 {
            e.0[(dim + 1) % EMBED_DIM] = extra;
        }
        e.l2_normalized()
    }

    fn meta(q: f32, path: &str) -> ObserveMeta {
        ObserveMeta { quality: q, source: "test".into(), face_path: Some(path.to_string()) }
    }

    fn tmp_db(tag: &str) -> std::path::PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!("rw-vis-{}-{}-{}.db", std::process::id(), tag, n))
    }

    #[test]
    fn avatar_schema_migration_is_idempotent_on_legacy_db() {
        let path = tmp_db("mig");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE persons(id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, name TEXT, created_at INTEGER NOT NULL);
                 CREATE TABLE clusters(id INTEGER PRIMARY KEY AUTOINCREMENT, person_id INTEGER NOT NULL, centroid BLOB NOT NULL, best_face_path TEXT, best_quality REAL NOT NULL DEFAULT 0, first_seen INTEGER NOT NULL, last_seen INTEGER NOT NULL, hits INTEGER NOT NULL DEFAULT 0, last_hit_at INTEGER, prompted_at INTEGER);",
            ).unwrap();
        }
        let mut idx = StrangerIndex::open(&path, test_cfg()).unwrap();
        ensure_avatar_schema(&idx.conn).unwrap();
        ensure_avatar_schema(&idx.conn).unwrap();
        let n: i64 = idx.conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('clusters') WHERE name='avatar_locked'",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(n, 1, "迁移后且重复执行只有 1 个 avatar_locked 列");
        let u = idx.observe(&emb(1, 0.0), meta(0.5, "a.jpg"), 1000).unwrap();
        assert!(u.created);
        let locked: bool = idx.conn.query_row("SELECT avatar_locked FROM clusters WHERE id=?1", params![u.cluster_id], |r| r.get(0)).unwrap();
        assert!(!locked, "新建簇默认不锁定");
        drop(idx);
        let _ = std::fs::remove_file(&path);
        let _ = Duration::from_secs(1);
    }

    #[test]
    fn locked_avatar_respects_observe_unlock_and_null_fill() {
        let mut idx = StrangerIndex::open_in_memory(test_cfg()).unwrap();
        let u1 = idx.observe(&emb(2, 0.0), meta(0.5, "p1.jpg"), 1000).unwrap();
        idx.conn.execute("UPDATE clusters SET avatar_locked=1 WHERE id=?1", params![u1.cluster_id]).unwrap();
        idx.observe(&emb(2, 0.02), meta(0.99, "p2.jpg"), 10_000).unwrap();
        let p: Option<String> = idx.conn.query_row("SELECT best_face_path FROM clusters WHERE id=?1", params![u1.cluster_id], |r| r.get(0)).unwrap();
        assert_eq!(p.as_deref(), Some("p1.jpg"), "锁定后高质量 observe 不覆盖头像");

        idx.conn.execute("UPDATE clusters SET avatar_locked=0 WHERE id=?1", params![u1.cluster_id]).unwrap();
        idx.observe(&emb(2, 0.03), meta(0.97, "p3.jpg"), 20_000).unwrap();
        let p2: Option<String> = idx.conn.query_row("SELECT best_face_path FROM clusters WHERE id=?1", params![u1.cluster_id], |r| r.get(0)).unwrap();
        assert_eq!(p2.as_deref(), Some("p3.jpg"), "解锁后恢复质量优先覆盖");

        idx.conn.execute("UPDATE clusters SET avatar_locked=1, best_face_path=NULL WHERE id=?1", params![u1.cluster_id]).unwrap();
        idx.observe(&emb(2, 0.01), meta(0.7, "first-fill.jpg"), 30_000).unwrap();
        let p3: Option<String> = idx.conn.query_row("SELECT best_face_path FROM clusters WHERE id=?1", params![u1.cluster_id], |r| r.get(0)).unwrap();
        assert_eq!(p3.as_deref(), Some("first-fill.jpg"), "锁定但头像 NULL 时允许首次填入");
    }

    #[test]
    fn split_respects_locked_best_face() {
        let mut idx = StrangerIndex::open_in_memory(test_cfg()).unwrap();
        let u1 = idx.observe(&emb(3, 0.0), meta(0.5, "keep.jpg"), 1000).unwrap();
        let u2 = idx.observe(&emb(3, 0.03), meta(0.95, "new-high.jpg"), 10_000).unwrap();
        idx.conn.execute("UPDATE clusters SET avatar_locked=1, best_face_path='keep.jpg', best_quality=0.5 WHERE id=?1", params![u1.cluster_id]).unwrap();
        let emb_ids: Vec<i64> = {
            let mut s = idx.conn.prepare("SELECT id FROM embeddings WHERE cluster_id=?1 ORDER BY quality DESC").unwrap();
            let rows = s.query_map(params![u1.cluster_id], |r| r.get(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        idx.split(emb_ids[0]).unwrap();
        let p: Option<String> = idx.conn.query_row("SELECT best_face_path FROM clusters WHERE id=?1", params![u1.cluster_id], |r| r.get(0)).unwrap();
        assert_eq!(p.as_deref(), Some("keep.jpg"), "split 重建时不覆盖锁定头像");
        let _ = u2;
    }

    #[test]
    fn merge_person_into_moves_embeddings_recomputes_and_cleans_source() {
        let mut idx = StrangerIndex::open_in_memory(test_cfg()).unwrap();
        let s1 = idx.observe(&emb(10, 0.0), meta(0.6, "src1.jpg"), 1000).unwrap();
        let s2 = idx.observe(&emb(10, 0.05), meta(0.8, "src2.jpg"), 2000).unwrap();
        assert_eq!(s1.cluster_id, s2.cluster_id);
        // 源人物下再放一个额外簇，验证多源簇一并迁入
        let extra_cid: i64 = {
            idx.conn.execute("INSERT INTO clusters(person_id, centroid, best_face_path, best_quality, first_seen, last_seen, hits, last_hit_at) VALUES(?1, ?2, NULL, 0.4, 1500, 1500, 1, 1500)", params![s1.person_id, vec_to_blob(&emb(10, 0.0))]).unwrap();
            let cid = idx.conn.last_insert_rowid();
            idx.insert_embedding(s1.person_id, Some(cid), &emb(10, 0.08), &meta(0.4, "src-extra.jpg"), 1500).unwrap();
            cid
        };
        let d1 = idx.observe(&emb(20, 0.0), meta(0.5, "dst.jpg"), 500).unwrap();
        idx.conn.execute("UPDATE clusters SET avatar_locked=1 WHERE id=?1", params![d1.cluster_id]).unwrap();
        let before_total: i64 = idx.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap();

        let moved = idx.merge_person_into(s1.person_id, s1.cluster_id, d1.person_id, d1.cluster_id).unwrap();
        assert_eq!(moved, 3, "源人物下 3 条 embeddings 全部迁到目标簇");
        assert!(idx.person_kind(s1.person_id).is_none(), "源 person 已删除");
        let src_left: i64 = idx.conn.query_row("SELECT COUNT(*) FROM clusters WHERE person_id=?1 OR id=?2", params![s1.person_id, extra_cid], |r| r.get(0)).unwrap();
        assert_eq!(src_left, 0, "源簇全部清理");
        let reps_src: i64 = idx.conn.query_row("SELECT COUNT(*) FROM cluster_reps WHERE cluster_id=?1 OR cluster_id=?2", params![s1.cluster_id, extra_cid], |r| r.get(0)).unwrap();
        assert_eq!(reps_src, 0, "源代表向量已清理");

        let total_after: i64 = idx.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap();
        assert_eq!(total_after, before_total, "合并不丢任何 embedding 行");
        let dst_emb: i64 = idx.conn.query_row("SELECT COUNT(*) FROM embeddings WHERE cluster_id=?1 AND person_id=?2", params![d1.cluster_id, d1.person_id], |r| r.get(0)).unwrap();
        assert_eq!(dst_emb, 4, "目标簇包含原 1 条 + 迁入 3 条");
        let misowned: i64 = idx.conn.query_row("SELECT COUNT(*) FROM embeddings WHERE cluster_id=?1 AND person_id<>?2", params![d1.cluster_id, d1.person_id], |r| r.get(0)).unwrap();
        assert_eq!(misowned, 0);

        let (face, lock, hits, first, last): (Option<String>, bool, i64, i64, i64) = idx.conn.query_row(
            "SELECT best_face_path, avatar_locked, hits, first_seen, last_seen FROM clusters WHERE id=?1",
            params![d1.cluster_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        ).unwrap();
        assert_eq!(face.as_deref(), Some("dst.jpg"), "目标非空头像与锁定保留");
        assert!(lock);
        assert_eq!(hits, 4);
        assert_eq!(first, 500);
        assert_eq!(last, 2000);
        let reps_n: i64 = idx.conn.query_row("SELECT COUNT(*) FROM cluster_reps WHERE cluster_id=?1", params![d1.cluster_id], |r| r.get(0)).unwrap();
        assert!(reps_n >= 2 && reps_n <= MAX_REPS as i64, "代表向量重算且在上限内: {reps_n}");
        let cent_len: i64 = idx.conn.query_row("SELECT LENGTH(centroid) FROM clusters WHERE id=?1", params![d1.cluster_id], |r| r.get(0)).unwrap();
        assert_eq!(cent_len as usize, EMBED_DIM * 4);

        // 目标头像为空时采用源最佳头像
        let s_a = idx.observe(&emb(30, 0.0), meta(0.88, "src-best.jpg"), 3000).unwrap();
        let d_b = idx.observe(&emb(40, 0.0), meta(0.4, "tmp.jpg"), 3000).unwrap();
        idx.conn.execute("UPDATE clusters SET best_face_path=NULL WHERE id=?1", params![d_b.cluster_id]).unwrap();
        idx.merge_person_into(s_a.person_id, s_a.cluster_id, d_b.person_id, d_b.cluster_id).unwrap();
        let face2: Option<String> = idx.conn.query_row("SELECT best_face_path FROM clusters WHERE id=?1", params![d_b.cluster_id], |r| r.get(0)).unwrap();
        assert_eq!(face2.as_deref(), Some("src-best.jpg"), "目标空头像时取源头像");
    }

    fn t5_split_tables_snapshot(idx: &StrangerIndex) -> (Vec<(i64, String, Option<String>)>, Vec<(i64, i64)>, Vec<(i64, i64, Option<i64>)>, Vec<(i64, i64)>) {
        let persons = {
            let mut s = idx.conn.prepare("SELECT id, kind, name FROM persons ORDER BY id").unwrap();
            let rows = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let clusters = {
            let mut s = idx.conn.prepare("SELECT id, person_id FROM clusters ORDER BY id").unwrap();
            let rows = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let embs = {
            let mut s = idx.conn.prepare("SELECT id, person_id, cluster_id FROM embeddings ORDER BY id").unwrap();
            let rows = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?))).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let reps = {
            let mut s = idx.conn.prepare("SELECT cluster_id, idx FROM cluster_reps ORDER BY cluster_id, idx").unwrap();
            let rows = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        (persons, clusters, embs, reps)
    }

    #[test]
    fn t5_fix1_split_failure_rolls_back_all_db_writes() {
        let mut idx = StrangerIndex::open_in_memory(test_cfg()).unwrap();
        let u1 = idx.observe(&emb(70, 0.0), meta(0.8, "a.jpg"), 1000).unwrap();
        let u2 = idx.observe(&emb(70, 0.02), meta(0.9, "b.jpg"), 10_000).unwrap();
        assert_eq!(u1.cluster_id, u2.cluster_id, "两条向量应在同一簇");
        let emb_ids: Vec<i64> = {
            let mut s = idx.conn.prepare("SELECT id FROM embeddings WHERE cluster_id=?1 ORDER BY id").unwrap();
            let rows = s.query_map(params![u1.cluster_id], |r| r.get(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let before = t5_split_tables_snapshot(&idx);

        // 在 split 已完成新建 person/cluster/reps 与 embeddings 迁移之后才触发的 UPDATE clusters 制造失败
        idx.conn.execute_batch("CREATE TRIGGER t5_fail_split_mid BEFORE UPDATE ON clusters BEGIN SELECT RAISE(FAIL, 'forced split failure'); END;").unwrap();
        let res = idx.split(emb_ids[0]);
        assert!(res.is_err(), "trigger 制造中途失败时 split 必须返回 Err");
        let after = t5_split_tables_snapshot(&idx);
        assert_eq!(after, before, "非原子 split 中途失败不得留下部分 DB 变更（含新建临时 person/cluster）");

        // 失败回滚后无残留状态，DROP trigger 后再次 split 应正常成功
        idx.conn.execute_batch("DROP TRIGGER t5_fail_split_mid").unwrap();
        let new_cid = idx.split(emb_ids[0]).unwrap();
        assert!(new_cid != u1.cluster_id);
        let new_cid_db: i64 = idx.conn.query_row("SELECT cluster_id FROM embeddings WHERE id=?1", params![emb_ids[0]], |r| r.get(0)).unwrap();
        assert_eq!(new_cid_db, new_cid);
    }

    #[test]
    fn t5_split_deletes_orphan_person_when_last_cluster_removed() {
        let mut idx = StrangerIndex::open_in_memory(test_cfg()).unwrap();
        let u = idx.observe(&emb(50, 0.0), meta(0.8, "only.jpg"), 1000).unwrap();
        let old_cid = u.cluster_id;
        let old_pid = u.person_id;
        let emb_id: i64 = idx.conn.query_row("SELECT id FROM embeddings WHERE cluster_id=?1 LIMIT 1", params![old_cid], |r| r.get(0)).unwrap();
        idx.split(emb_id).unwrap();
        let old_cluster_n: i64 = idx.conn.query_row("SELECT COUNT(*) FROM clusters WHERE id=?1", params![old_cid], |r| r.get(0)).unwrap();
        assert_eq!(old_cluster_n, 0, "唯一向量拆走后旧空 cluster 删除");
        let old_person_n: i64 = idx.conn.query_row("SELECT COUNT(*) FROM persons WHERE id=?1", params![old_pid], |r| r.get(0)).unwrap();
        assert_eq!(old_person_n, 0, "唯一簇拆空后 0 簇孤儿 persons 行必须删除");
        let total_persons: i64 = idx.conn.query_row("SELECT COUNT(*) FROM persons", [], |r| r.get(0)).unwrap();
        assert_eq!(total_persons, 1, "只剩拆分产生的新 person，不留孤儿 person");
    }

    #[test]
    fn t5_split_keeps_person_with_other_clusters() {
        let mut idx = StrangerIndex::open_in_memory(test_cfg()).unwrap();
        let u = idx.observe(&emb(61, 0.0), meta(0.8, "c1.jpg"), 1000).unwrap();
        let pid = u.person_id;
        let cid1 = u.cluster_id;
        idx.conn.execute(
            "INSERT INTO clusters(person_id, centroid, best_face_path, best_quality, first_seen, last_seen, hits, last_hit_at) VALUES(?1, ?2, NULL, 0.7, 500, 500, 1, 500)",
            params![pid, vec_to_blob(&emb(62, 0.0))],
        ).unwrap();
        let cid2 = idx.conn.last_insert_rowid();
        let emb_id: i64 = idx.conn.query_row("SELECT id FROM embeddings WHERE cluster_id=?1 LIMIT 1", params![cid1], |r| r.get(0)).unwrap();
        idx.split(emb_id).unwrap();
        let c1_n: i64 = idx.conn.query_row("SELECT COUNT(*) FROM clusters WHERE id=?1", params![cid1], |r| r.get(0)).unwrap();
        assert_eq!(c1_n, 0);
        let p_n: i64 = idx.conn.query_row("SELECT COUNT(*) FROM persons WHERE id=?1", params![pid], |r| r.get(0)).unwrap();
        assert_eq!(p_n, 1, "该 person 仍有其它 cluster 时必须保留 person 行");
        let c2_n: i64 = idx.conn.query_row("SELECT COUNT(*) FROM clusters WHERE id=?1 AND person_id=?2", params![cid2, pid], |r| r.get(0)).unwrap();
        assert_eq!(c2_n, 1);
    }

    #[test]
    fn t4_name_person_as_family_guest_restore_and_name_lookup() {
        let mut idx = StrangerIndex::open_in_memory(test_cfg()).unwrap();
        let u1 = idx.observe(&emb(4, 0.0), meta(0.8, "a.jpg"), 1000).unwrap();
        let pid = u1.person_id;
        let cid = u1.cluster_id;

        assert!(idx.name_person_as(pid, "family", "妈妈").is_ok());
        assert_eq!(idx.person_kind(pid).as_deref(), Some("family"));
        assert_eq!(idx.person_name_by_cluster(cid).as_deref(), Some("妈妈"));

        assert!(idx.name_person_as(pid, "guest", " 访客乙 ").is_ok());
        assert_eq!(idx.person_kind(pid).as_deref(), Some("guest"));
        assert_eq!(idx.person_name_by_cluster(cid).as_deref(), Some("访客乙"));

        assert!(idx.name_person_as(pid, "alien", "外星").is_err(), "alien 必须拒绝");
        assert_eq!(idx.person_kind(pid).as_deref(), Some("guest"), "非法 kind 失败不得改 DB");

        idx.ignore_person(pid).unwrap();
        assert_eq!(idx.person_kind(pid).as_deref(), Some("ignored"));
        idx.restore_person(pid).expect("restore ignored person");
        assert_eq!(idx.person_kind(pid).as_deref(), Some("stranger"));
        assert_eq!(idx.person_name_by_cluster(cid), None, "restore 后 name=NULL 返回 None");

        idx.block_person(pid).unwrap();
        idx.restore_person(pid).expect("restore blocked person");
        assert_eq!(idx.person_kind(pid).as_deref(), Some("stranger"));
        assert!(idx.restore_person(999_999).is_err(), "不存在 person id 返回 Err");
    }
}
