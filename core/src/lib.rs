pub mod appserver;
pub mod auto_repair;
pub mod autostart;
pub mod backup_cleanup;
pub mod balance;
pub mod codex_compat_check;
pub mod codex_integration;
pub mod codex_paths;
pub mod config;
pub mod data_dir;
pub mod global_state;
pub mod image_slim;
pub mod key_pool;
pub mod logging;
pub mod migration;
pub mod migration_history;
pub mod model_fetch;
pub mod model_repair;
pub mod reasoning;
pub mod recent_key_usage;
pub mod repair;
pub mod rewrite;
pub mod roots_repair;
pub mod secrets;
pub mod server;
pub mod task_center;
pub mod unified_scan;
pub mod update;
pub mod validation;
pub mod velopack_runtime;

/// 测试内串行化对迁移模块进程级 `MIGRATION` try_lock 的访问，避免并行单测互相抢锁抖动。
#[cfg(test)]
pub(crate) static MIGRATION_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) mod test_util {
    use std::ops::Deref;
    use std::path::PathBuf;

    /// 测试临时目录守卫：测试成功（未 panic）即删除，失败保留现场
    ///（与 updater journal 的「失败保留」策略一致）。
    pub(crate) struct TempWorkDir(PathBuf);

    impl TempWorkDir {
        pub(crate) fn new(tag: &str) -> Self {
            Self(std::env::temp_dir().join(format!("halcyon-{tag}-{}", uuid::Uuid::new_v4())))
        }
    }

    impl Deref for TempWorkDir {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf {
            &self.0
        }
    }

    impl Drop for TempWorkDir {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}
