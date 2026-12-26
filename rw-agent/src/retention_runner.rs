//! 后台自动清理线程与单次执行入口。

use rw_core::load_config_with_root;
use rw_core::retention::{self, CleanupRunDto, RetentionPolicy};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub const DEFAULT_INITIAL_DELAY: Duration = Duration::from_secs(15);
pub const AUTO_DISABLED_REASON: &str = "自动清理已关闭";

pub fn next_interval(check_minutes: u64, override_interval: Option<Duration>) -> Duration {
    if let Some(d) = override_interval {
        return d.max(Duration::from_millis(1));
    }
    Duration::from_secs(check_minutes.clamp(1, 1440) * 60)
}

pub fn run_auto_cleanup_once(root: &Path, config_path: &Path, trigger: &str) -> Result<CleanupRunDto, String> {
    run_auto_cleanup_once_with_stop(root, config_path, trigger, None)
}

pub fn run_auto_cleanup_once_with_stop(
    root: &Path, config_path: &Path, trigger: &str, stop_flag: Option<&AtomicBool>,
) -> Result<CleanupRunDto, String> {
    let cfg = load_config_with_root(config_path, Some(root))?;
    let policy = RetentionPolicy::from_app_config(&cfg);
    if trigger == "auto" && !policy.auto_clean {
        return Ok(CleanupRunDto {
            ran: false, skipped_reason: AUTO_DISABLED_REASON.into(), trigger: trigger.to_string(),
            last_run_ms: rw_core::now_ms(), ..Default::default()
        });
    }
    let should_stop = || stop_flag.map(|f| f.load(Ordering::Relaxed)).unwrap_or(false);
    retention::run_auto_cleanup(root, &policy, trigger, rw_core::now_ms(), &retention::permanent_delete, &should_stop)
}

pub struct StorageCleanupHandle {
    stop_tx: Option<mpsc::Sender<()>>,
    stop_flag: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}
impl StorageCleanupHandle {
    fn finish(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
            drop(tx);
        }
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
    pub fn stop_and_join(mut self) { self.finish(); }
    pub fn shutdown(self) { self.stop_and_join(); }
}
impl Drop for StorageCleanupHandle {
    fn drop(&mut self) { self.finish(); }
}

pub fn spawn_storage_cleanup(
    root: impl AsRef<Path>, config_path: impl AsRef<Path>,
    initial_delay: Duration, test_interval: Option<Duration>,
) -> StorageCleanupHandle {
    let root: PathBuf = root.as_ref().to_path_buf();
    let config_path: PathBuf = config_path.as_ref().to_path_buf();
    let (tx, rx) = mpsc::channel::<()>();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let flag2 = stop_flag.clone();
    let join = thread::spawn(move || {
        let mut wait = initial_delay;
        loop {
            match rx.recv_timeout(wait) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if flag2.load(Ordering::Relaxed) { break; }
            if let Err(e) = run_auto_cleanup_once_with_stop(&root, &config_path, "auto", Some(&flag2)) {
                eprintln!("room-watch auto retention failed: {e}");
            }
            if flag2.load(Ordering::Relaxed) { break; }
            // 每轮后重新读取最新 check_minutes（配置热生效）
            let minutes = load_config_with_root(&config_path, Some(&root))
                .map(|c| RetentionPolicy::from_app_config(&c).check_minutes)
                .unwrap_or(10);
            wait = next_interval(minutes, test_interval);
        }
    });
    StorageCleanupHandle { stop_tx: Some(tx), stop_flag, join: Some(join) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rw_core::paths::DataPaths;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    struct Fx { root: PathBuf, cfg: PathBuf }
    impl Fx {
        fn new(tag: &str, yaml: &str) -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let n = N.fetch_add(1, Ordering::SeqCst);
            let root = std::env::temp_dir().join(format!("rw-agent-ret-{}-{}-{}", std::process::id(), tag, n));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("data/captures")).unwrap();
            let cfg = root.join("config.yaml");
            fs::write(&cfg, yaml).unwrap();
            Self { root, cfg }
        }
        fn make_old_orphan(&self, name: &str) -> PathBuf {
            let p = self.root.join("data/captures").join(name);
            fs::write(&p, b"old-bytes").unwrap();
            let t = SystemTime::now() - Duration::from_secs(40 * 86_400);
            fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
            p
        }
    }
    impl Drop for Fx { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); } }

    #[test]
    fn auto_switch_respected_but_manual_rules_runs() {
        let fx = Fx::new("switch", "storage:\n  auto_clean: false\nsnapshot:\n  keep_days: 1\n");
        let p = fx.make_old_orphan("orphan.jpg");
        let r = run_auto_cleanup_once(&fx.root, &fx.cfg, "auto").unwrap();
        assert!(!r.ran);
        assert_eq!(r.skipped_reason, "自动清理已关闭");
        assert!(p.exists());
        let r2 = run_auto_cleanup_once(&fx.root, &fx.cfg, "manual_rules").unwrap();
        assert!(r2.ran);
        assert!(!p.exists(), "手动规则触发物理删除孤儿老文件");
        assert_eq!(rw_core::retention::read_last_cleanup(&fx.root).unwrap().trigger, "manual_rules");
    }

    #[test]
    fn next_interval_clamp_and_override() {
        assert_eq!(next_interval(0, None), Duration::from_secs(60));
        assert_eq!(next_interval(2000, None), Duration::from_secs(1440 * 60));
        assert_eq!(next_interval(5, None), Duration::from_secs(300));
        assert_eq!(next_interval(5, Some(Duration::from_millis(50))), Duration::from_millis(50));
    }

    #[test]
    fn thread_runs_and_shuts_down_and_drop_cleanly() {
        let fx = Fx::new("thread", "snapshot:\n  keep_days: 1\nstorage:\n  auto_clean: true\n  protect_seconds: 60\n");
        let p = fx.make_old_orphan("bg_orphan.jpg");
        let h = spawn_storage_cleanup(&fx.root, &fx.cfg, Duration::from_millis(30), Some(Duration::from_millis(100)));
        let deadline = Instant::now() + Duration::from_secs(3);
        while p.exists() && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        assert!(!p.exists(), "后台线程在测试间隔内完成清理");
        let t0 = Instant::now();
        h.stop_and_join();
        assert!(t0.elapsed() < Duration::from_secs(2), "shutdown 必须 <2s");
        assert!(DataPaths::new(&fx.root).state_dir().join("storage_cleanup.lock").is_file(), "持久锁文件保留");
        let probe = rw_core::retention::CleanupLock::acquire(&fx.root, rw_core::now_ms()).unwrap();
        assert!(probe.is_some(), "线程退出后 OS 字节锁已释放");

        // 长睡眠中 Drop 也应立即唤醒并 <2s 退出
        let fx2 = Fx::new("drop", "storage:\n  auto_clean: true\n");
        let t1 = Instant::now();
        {
            let _h = spawn_storage_cleanup(&fx2.root, &fx2.cfg, Duration::from_secs(60), None);
        }
        assert!(t1.elapsed() < Duration::from_secs(2), "Drop 阻塞过久");
        let _ = UNIX_EPOCH;
    }
}
