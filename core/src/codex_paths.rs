//! Codex 目录路径与分片安全读取上限的单一事实源。

use std::path::{Path, PathBuf};

/// 解压或读取单个 rollout 分片的总字节安全上限（512 MiB，防压缩炸弹）。
pub const MAX_SHARD_BYTES: u64 = 512 * 1024 * 1024;

/// 读取单条 rollout 记录行的安全上限（64 MiB）。
pub const MAX_LINE_BYTES: u64 = 64 * 1024 * 1024;

/// Zstandard 解压窗口上限（2^26 = 64 MiB，防压缩炸弹）。
pub const ZSTD_WINDOW_LOG_MAX: u32 = 26;

/// 离线图片扫描与瘦身共用的最小单行字节门槛（> 64 KB 才计入并允许改写）。
pub const MIN_SLIMMABLE_IMAGE_LINE_BYTES: usize = 64 * 1024;

/// 定位当前用户 `~/.codex` 目录。
pub fn codex_home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .map(|h| h.join(".codex"))
}

/// 活跃会话分片目录 `<codex_home>/sessions`。
pub fn sessions_dir(home: &Path) -> PathBuf {
    home.join("sessions")
}

/// 归档会话分片目录 `<codex_home>/archived_sessions`。
pub fn archived_sessions_dir(home: &Path) -> PathBuf {
    home.join("archived_sessions")
}

/// 返回 `[sessions, archived_sessions]` 两个会话根目录。
pub fn all_sessions_dirs(home: &Path) -> [PathBuf; 2] {
    [sessions_dir(home), archived_sessions_dir(home)]
}

/// 标准任务索引数据库路径 `<codex_home>/state_5.sqlite`。
pub fn state_db_path(home: &Path) -> PathBuf {
    home.join("state_5.sqlite")
}

/// 在 `codex_home` 下查找版本号最大的 `state_<N>.sqlite`。
pub fn find_latest_state_db(home: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(home).ok()?;
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let version = name
                .strip_prefix("state_")?
                .strip_suffix(".sqlite")?
                .parse::<u64>()
                .ok()?;
            Some((version, entry.path()))
        })
        .max_by_key(|(version, _)| *version)
        .map(|(_, path)| path)
}

/// 任务删除前备份根目录 `<data_dir>/deleted-backups`。
pub fn deleted_backups_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("deleted-backups")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_helpers_and_constants_match_contract() {
        let base = Path::new("synthetic-codex");
        assert_eq!(sessions_dir(base), base.join("sessions"));
        assert_eq!(archived_sessions_dir(base), base.join("archived_sessions"));
        assert_eq!(
            all_sessions_dirs(base),
            [base.join("sessions"), base.join("archived_sessions")]
        );
        assert_eq!(state_db_path(base), base.join("state_5.sqlite"));
        assert_eq!(
            deleted_backups_dir(Path::new("synthetic-data")),
            Path::new("synthetic-data").join("deleted-backups")
        );

        assert_eq!(MAX_SHARD_BYTES, 512 * 1024 * 1024);
        assert_eq!(MAX_LINE_BYTES, 64 * 1024 * 1024);
        assert_eq!(ZSTD_WINDOW_LOG_MAX, 26);
        assert_eq!(MIN_SLIMMABLE_IMAGE_LINE_BYTES, 64 * 1024);
    }

    #[test]
    fn find_latest_state_db_picks_highest_numeric_version() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state_4.sqlite"), b"").unwrap();
        std::fs::write(dir.path().join("state_5.sqlite"), b"").unwrap();
        std::fs::write(dir.path().join("state_12.sqlite"), b"").unwrap();
        std::fs::write(dir.path().join("state_bad.sqlite"), b"").unwrap();

        let latest = find_latest_state_db(dir.path()).unwrap();
        assert_eq!(
            latest.file_name().and_then(|n| n.to_str()),
            Some("state_12.sqlite")
        );
    }
}
