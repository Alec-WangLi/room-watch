//! 陌生人聚类（SQLite）：代表向量 max-cosine 归并 + 质量加权质心 + 事件去重 + 3 次提醒一次
use std::path::Path;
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
  prompted_at INTEGER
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
        conn.execute_batch(SCHEMA).map_err(e2s)?;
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
        self.conn
            .execute("DELETE FROM cluster_reps WHERE cluster_id=?1", params![cluster_id])
            .map_err(e2s)?;
        for (i, (rv, rq)) in reps.iter().enumerate() {
            self.conn
                .execute(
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
                let (best_q2, best_path2) = if quality > best_q {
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

    /// 把人物置为指定身份（`known` / `owner`）并写入称呼。
    pub fn name_person_as(&mut self, person_id: i64, kind: &str, name: &str) -> Result<(), String> {
        let k = match kind {
            "owner" => "owner",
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
        let row: Option<(i64, Option<i64>, Vec<u8>, f32, Option<String>, i64)> = self
            .conn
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

        self.conn
            .execute("INSERT INTO persons(kind, name, created_at) VALUES('stranger', NULL, ?1)", params![created_at])
            .map_err(e2s)?;
        let new_pid = self.conn.last_insert_rowid();
        self.conn
            .execute(
                "INSERT INTO clusters(person_id, centroid, best_face_path, best_quality, first_seen, last_seen, hits, last_hit_at, prompted_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?5, 1, ?5, NULL)",
                params![new_pid, vec_to_blob(&emb), face_path, quality, created_at],
            )
            .map_err(e2s)?;
        let new_cid = self.conn.last_insert_rowid();
        self.store_reps(new_cid, &[(emb, quality)])?;
        self.conn
            .execute(
                "UPDATE embeddings SET cluster_id=?1, person_id=?2 WHERE id=?3",
                params![new_cid, new_pid, embedding_id],
            )
            .map_err(e2s)?;

        // 重建旧簇代表集与质心（排除已迁走的 embedding）
        let remaining: Vec<(Vec<u8>, f32, Option<String>)> = {
            let mut stmt = self
                .conn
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
            self.store_reps(old_cid, &[])?;
            self.conn
                .execute("DELETE FROM clusters WHERE id=?1", params![old_cid])
                .map_err(e2s)?;
        } else {
            let reps: Vec<(Embedding, f32)> = remaining
                .iter()
                .take(MAX_REPS)
                .map(|(b, q, _)| (blob_to_emb(b), *q))
                .collect();
            let centroid = Self::recompute_centroid(&reps);
            self.store_reps(old_cid, &reps)?;
            let best_q = remaining[0].1;
            let best_path = remaining[0].2.clone();
            self.conn
                .execute(
                    "UPDATE clusters SET centroid=?1, best_quality=?2, best_face_path=?3 WHERE id=?4",
                    params![vec_to_blob(&centroid), best_q, best_path, old_cid],
                )
                .map_err(e2s)?;
        }
        let _ = old_pid;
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

    pub fn person_kind(&self, person_id: i64) -> Option<String> {
        self.conn
            .query_row("SELECT kind FROM persons WHERE id=?1", params![person_id], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
    }
}
