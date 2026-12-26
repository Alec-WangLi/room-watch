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
}
