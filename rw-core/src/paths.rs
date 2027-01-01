//! 数据与文件布局：全部路径从「数据根」推导，不写死盘符。
use std::path::{Path, PathBuf};

/// 绝对路径（含盘符/根）原样返回；相对路径挂在 `base` 下。
pub fn resolve_from(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    // 统一用 `/` 拼接（Windows 同样接受），避免混用 `\` 产生 `D:/proj\\var/...`
    let b = base.to_string_lossy().replace('\\', "/");
    let r = raw.replace('\\', "/");
    let r = r.trim_start_matches("./");
    if b.is_empty() {
        PathBuf::from(r)
    } else {
        PathBuf::from(format!("{}/{}", b.trim_end_matches('/'), r))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPaths {
    pub root: PathBuf,
}

impl DataPaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 数据根 = 配置文件所在目录（旧版 PROJECT_ROOT 语义；与 CWD 无关）。
    pub fn from_config_path(config_path: &Path) -> Self {
        let abs = std::env::current_dir()
            .map(|cwd| if config_path.is_absolute() { config_path.to_path_buf() } else { cwd.join(config_path) })
            .unwrap_or_else(|_| config_path.to_path_buf());
        let root = abs.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
        Self { root }
    }

    pub fn resolve(&self, raw: &str) -> PathBuf {
        resolve_from(&self.root, raw)
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }
    pub fn captures_dir(&self) -> PathBuf {
        self.data_dir().join("captures")
    }
    pub fn identity_dir(&self) -> PathBuf {
        self.data_dir().join("identity")
    }
    pub fn var_dir(&self) -> PathBuf {
        self.root.join("var")
    }
    pub fn db_dir(&self) -> PathBuf {
        self.var_dir().join("db")
    }
    pub fn outbox_db(&self) -> PathBuf {
        self.db_dir().join("outbox.db")
    }
    pub fn vision_db(&self) -> PathBuf {
        self.db_dir().join("vision.db")
    }
    pub fn state_dir(&self) -> PathBuf {
        self.var_dir().join("state")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.var_dir().join("logs")
    }
    pub fn media_dir(&self) -> PathBuf {
        self.var_dir().join("outbox")
    }
}

/// 抓拍目录统一解析：优先 `snapshot.dir` 非空字符串（相对路径按 root 解析，幂等），缺失回退默认 `data/captures`。
pub fn resolve_captures_dir(root: &Path, cfg: &crate::config::AppConfig) -> PathBuf {
    let dir = cfg
        .snapshot
        .as_ref()
        .and_then(|s| s.get("dir"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match dir {
        Some(d) => resolve_from(root, d),
        None => DataPaths::new(root).captures_dir(),
    }
}

/// 事件/outbox 库统一解析：优先 `outbox.database` trim 非空（相对路径按 root 解析），空回退默认库路径。
pub fn resolve_outbox_db(root: &Path, cfg: &crate::config::AppConfig) -> PathBuf {
    let s = cfg.outbox.database.trim();
    if s.is_empty() {
        DataPaths::new(root).outbox_db()
    } else {
        resolve_from(root, s)
    }
}

/// 按 root 从配置文件读取并同时解析 `(captures_dir, outbox_db)`；读配置失败回退默认 DataPaths。
/// 若只有 `config.local.yaml` 而无 `config.yaml`，用默认配置与 local 深合并兜底。
pub fn configured_data_dirs(root: &Path) -> (PathBuf, PathBuf) {
    let main = root.join("config.yaml");
    let loaded = crate::config::load_config_with_root(&main, Some(root)).or_else(|e| {
        let local = root.join("config.local.yaml");
        if main.exists() || !local.is_file() {
            return Err(e);
        }
        let base = serde_yaml::to_value(crate::config::AppConfig::default()).map_err(|err| err.to_string())?;
        let raw = std::fs::read_to_string(&local).map_err(|err| format!("read {}: {err}", local.display()))?;
        let over: serde_yaml::Value = serde_yaml::from_str(&raw).map_err(|err| format!("yaml local: {err}"))?;
        let merged = crate::config::merge_yaml(base, over);
        serde_yaml::from_value(merged).map_err(|err| format!("config schema (local only): {err}"))
    });
    match loaded {
        Ok(cfg) => (resolve_captures_dir(root, &cfg), resolve_outbox_db(root, &cfg)),
        Err(_) => {
            let p = DataPaths::new(root);
            (p.captures_dir(), p.outbox_db())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_derive_from_root_no_drive_letter() {
        let p = DataPaths::new(PathBuf::from("D:/proj"));
        assert_eq!(p.captures_dir(), PathBuf::from("D:/proj/data/captures"));
        assert_eq!(p.outbox_db(), PathBuf::from("D:/proj/var/db/outbox.db"));
        assert_eq!(p.vision_db(), PathBuf::from("D:/proj/var/db/vision.db"));
        assert_eq!(p.state_dir(), PathBuf::from("D:/proj/var/state"));
        // 绝对路径不重复拼接
        assert_eq!(p.resolve("C:/abs/x.db"), PathBuf::from("C:/abs/x.db"));
        assert_eq!(p.resolve("var/db/outbox.db"), PathBuf::from("D:/proj/var/db/outbox.db"));
    }

    #[test]
    fn resolve_helpers_relative_absolute_and_empty_fallback() {
        let root = PathBuf::from("D:/rw_root");
        let mut cfg = crate::config::AppConfig::default();
        assert_eq!(resolve_captures_dir(&root, &cfg), PathBuf::from("D:/rw_root/data/captures"));
        assert_eq!(resolve_outbox_db(&root, &cfg), PathBuf::from("D:/rw_root/var/db/outbox.db"));

        cfg.snapshot = Some(serde_yaml::from_str("dir: custom_shots").unwrap());
        cfg.outbox.database = " var/db/custom.db ".into();
        assert_eq!(resolve_captures_dir(&root, &cfg), PathBuf::from("D:/rw_root/custom_shots"));
        assert_eq!(resolve_outbox_db(&root, &cfg), PathBuf::from("D:/rw_root/var/db/custom.db"));

        cfg.snapshot = Some(serde_yaml::from_str("dir: '  '").unwrap());
        cfg.outbox.database = "   ".into();
        assert_eq!(resolve_captures_dir(&root, &cfg), PathBuf::from("D:/rw_root/data/captures"));
        assert_eq!(resolve_outbox_db(&root, &cfg), PathBuf::from("D:/rw_root/var/db/outbox.db"));

        cfg.snapshot = Some(serde_yaml::from_str("dir: 'E:/abs_shots'").unwrap());
        cfg.outbox.database = "E:/abs_db/o.db".into();
        assert_eq!(resolve_captures_dir(&root, &cfg), PathBuf::from("E:/abs_shots"));
        assert_eq!(resolve_outbox_db(&root, &cfg), PathBuf::from("E:/abs_db/o.db"));
    }

    #[test]
    fn configured_data_dirs_main_local_only_and_missing_config() {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!("rw_paths_cfg_{}_{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));

        let r1 = base.join("main_plus_local");
        std::fs::create_dir_all(&r1).unwrap();
        std::fs::write(r1.join("config.yaml"), r#"snapshot:
  dir: custom_shots
outbox:
  database: var/db/custom.db
"#).unwrap();
        std::fs::write(r1.join("config.local.yaml"), r#"notify:
  send_video: false
"#).unwrap();
        assert_eq!(configured_data_dirs(&r1), (r1.join("custom_shots"), r1.join("var/db/custom.db")));

        let r2 = base.join("local_only");
        std::fs::create_dir_all(&r2).unwrap();
        std::fs::write(r2.join("config.local.yaml"), r#"snapshot:
  dir: local_shots
outbox:
  database: local/db.db
"#).unwrap();
        assert_eq!(configured_data_dirs(&r2), (r2.join("local_shots"), r2.join("local/db.db")));

        let r3 = base.join("no_config");
        std::fs::create_dir_all(&r3).unwrap();
        assert_eq!(configured_data_dirs(&r3), (r3.join("data/captures"), r3.join("var/db/outbox.db")));

        let _ = std::fs::remove_dir_all(&base);
    }
}
