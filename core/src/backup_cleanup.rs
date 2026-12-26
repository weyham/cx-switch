//! Halcyon 历史备份扫描与安全清理（B13）。
//!
//! 仅扫描 Halcyon 自身生成的白名单备份文件（严禁触碰 `config.toml.bak-*`、
//! `plugins/`、`.tmp/`、`node_modules/` 等外部备份）：
//! - `codex_home` 根目录（不递归）：
//!   - `state_5.sqlite.bak-migration-*`
//!   - `thread_history_1.sqlite.bak-projection-*`
//! - `codex_home/sessions` 与 `codex_home/archived_sessions`（递归，不跟随符号链接）：
//!   - `*.bak-migration-*`
//!   - `*.bak-slim-*`

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const MS_PER_DAY: u64 = 86_400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackupKind {
    Migration,
    Slim,
    Projection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupEntry {
    pub path: PathBuf,
    pub original_key: String,
    pub kind: BackupKind,
    pub bytes: u64,
    pub modified_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum CleanupPolicy {
    KeepLatestPerFile { keep: usize },
    OlderThanDays { days: u64 },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupScanSummary {
    pub total_count: usize,
    pub total_bytes: u64,
    pub entries: Vec<BackupEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPreview {
    pub total_count: usize,
    pub total_bytes: u64,
    pub match_count: usize,
    pub match_bytes: u64,
    pub entries: Vec<BackupEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupResult {
    pub deleted_count: usize,
    pub freed_bytes: u64,
    pub failed: Vec<String>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn modified_ms_from_meta(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn classify_root_backup(file_name: &str) -> Option<(&'static str, BackupKind)> {
    if let Some(suffix) = file_name.strip_prefix("state_5.sqlite.bak-migration-") {
        if !suffix.is_empty() {
            return Some(("state_5.sqlite", BackupKind::Migration));
        }
    }
    if let Some(suffix) = file_name.strip_prefix("thread_history_1.sqlite.bak-projection-") {
        if !suffix.is_empty() {
            return Some(("thread_history_1.sqlite", BackupKind::Projection));
        }
    }
    None
}

fn classify_session_backup(file_name: &str) -> Option<(&str, BackupKind)> {
    if let Some((base, suffix)) = file_name.split_once(".bak-migration-") {
        if !base.is_empty() && !suffix.is_empty() {
            return Some((base, BackupKind::Migration));
        }
    }
    if let Some((base, suffix)) = file_name.split_once(".bak-slim-") {
        if !base.is_empty() && !suffix.is_empty() {
            return Some((base, BackupKind::Slim));
        }
    }
    None
}

fn normalize_rel_key(rel_dir: &Path, base_name: &str) -> String {
    let mut parts = Vec::new();
    for c in rel_dir.components() {
        parts.push(c.as_os_str().to_string_lossy().into_owned());
    }
    parts.push(base_name.to_string());
    parts.join("/")
}

fn walk_session_dir(root_label: &str, dir: &Path, base_dir: &Path, out: &mut Vec<BackupEntry>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(sym_meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() {
            continue;
        }
        if sym_meta.is_dir() {
            walk_session_dir(root_label, &path, base_dir, out);
            continue;
        }
        if !sym_meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((orig_name, kind)) = classify_session_backup(name) else {
            continue;
        };
        let rel_parent = path
            .parent()
            .and_then(|p| p.strip_prefix(base_dir).ok())
            .unwrap_or_else(|| Path::new(""));
        let mut full_rel = PathBuf::from(root_label);
        if !rel_parent.as_os_str().is_empty() {
            full_rel.push(rel_parent);
        }
        let original_key = normalize_rel_key(&full_rel, orig_name);
        out.push(BackupEntry {
            path,
            original_key,
            kind,
            bytes: sym_meta.len(),
            modified_ms: modified_ms_from_meta(&sym_meta),
        });
    }
}

/// 扫描 `codex_home` 下全部属于 Halcyon 白名单的历史备份文件（只读，不跟随符号链接）。
pub fn scan_backups(codex_home: &Path) -> BackupScanSummary {
    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(codex_home) {
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(sym_meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some((orig_key, kind)) = classify_root_backup(name) {
                entries.push(BackupEntry {
                    path,
                    original_key: orig_key.to_string(),
                    kind,
                    bytes: sym_meta.len(),
                    modified_ms: modified_ms_from_meta(&sym_meta),
                });
            }
        }
    }
    for sub in ["sessions", "archived_sessions"] {
        let dir = codex_home.join(sub);
        if let Ok(meta) = std::fs::symlink_metadata(&dir) {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                walk_session_dir(sub, &dir, &dir, &mut entries);
            }
        }
    }
    entries.sort_by(|a, b| {
        b.modified_ms
            .cmp(&a.modified_ms)
            .then_with(|| a.path.cmp(&b.path))
    });
    let total_bytes = entries.iter().map(|e| e.bytes).sum();
    let total_count = entries.len();
    BackupScanSummary {
        total_count,
        total_bytes,
        entries,
    }
}

/// 按策略筛选待清理的备份条目。
pub fn select_for_cleanup(
    entries: &[BackupEntry],
    policy: CleanupPolicy,
    now_epoch_ms: u64,
) -> Vec<BackupEntry> {
    match policy {
        CleanupPolicy::KeepLatestPerFile { keep } => {
            let mut groups: BTreeMap<&str, Vec<&BackupEntry>> = BTreeMap::new();
            for entry in entries {
                groups
                    .entry(entry.original_key.as_str())
                    .or_default()
                    .push(entry);
            }
            let mut selected = Vec::new();
            for (_, mut group) in groups {
                group.sort_by(|a, b| {
                    b.modified_ms
                        .cmp(&a.modified_ms)
                        .then_with(|| a.path.cmp(&b.path))
                });
                for entry in group.into_iter().skip(keep) {
                    selected.push(entry.clone());
                }
            }
            selected
        }
        CleanupPolicy::OlderThanDays { days } => {
            let cutoff = now_epoch_ms.saturating_sub(days.saturating_mul(MS_PER_DAY));
            entries
                .iter()
                .filter(|e| e.modified_ms < cutoff)
                .cloned()
                .collect()
        }
    }
}

/// 生成清理预览（汇总 + 命中的数量与字节数）。
pub fn preview_cleanup(codex_home: &Path, policy: CleanupPolicy) -> CleanupPreview {
    let summary = scan_backups(codex_home);
    let matched = select_for_cleanup(&summary.entries, policy, now_ms());
    let match_bytes = matched.iter().map(|e| e.bytes).sum();
    CleanupPreview {
        total_count: summary.total_count,
        total_bytes: summary.total_bytes,
        match_count: matched.len(),
        match_bytes,
        entries: summary.entries,
    }
}

fn is_whitelisted_relative(canon_home: &Path, canon_path: &Path) -> bool {
    let Ok(rel) = canon_path.strip_prefix(canon_home) else {
        return false;
    };
    let components: Vec<_> = rel.components().collect();
    if components.len() == 1 {
        let Some(name) = components[0].as_os_str().to_str() else {
            return false;
        };
        return classify_root_backup(name).is_some();
    }
    if components.len() >= 2 {
        let first = components[0].as_os_str().to_string_lossy();
        if first != "sessions" && first != "archived_sessions" {
            return false;
        }
        let Some(name) = components.last().and_then(|c| c.as_os_str().to_str()) else {
            return false;
        };
        return classify_session_backup(name).is_some();
    }
    false
}

/// 按策略执行安全清理（fail closed）：
/// 1. 拒绝在自动修复执行中或存在未完成迁移标记时清理；
/// 2. 服务端重新扫描，拒绝任何外部传入路径；
/// 3. 删除前逐项复核非符号链接、规范路径位于 `codex_home` 内且匹配精确白名单；
/// 4. 单项删除失败继续处理其余项并汇总失败清单。
pub fn cleanup_backups(
    codex_home: &Path,
    policy: CleanupPolicy,
    auto_repair_executing: bool,
) -> Result<CleanupResult, String> {
    if auto_repair_executing {
        return Err("正在执行自动修复，暂不允许清理历史备份".to_string());
    }
    if crate::migration::has_pending_migration(codex_home) {
        return Err(
            "检测到未完成的迁移标记（state_5.halcyon-migration.pending），请先核对并恢复后再清理备份"
                .to_string(),
        );
    }
    let canon_home = codex_home
        .canonicalize()
        .map_err(|e| format!("无法解析数据目录路径：{e}"))?;
    let summary = scan_backups(codex_home);
    let selected = select_for_cleanup(&summary.entries, policy, now_ms());

    let mut result = CleanupResult::default();
    for entry in selected {
        let file_label = entry
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".to_string());
        let sym_meta = match std::fs::symlink_metadata(&entry.path) {
            Ok(m) => m,
            Err(e) => {
                result.failed.push(format!("{file_label}：读取失败（{e}）"));
                continue;
            }
        };
        if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
            result
                .failed
                .push(format!("{file_label}：已跳过非普通文件"));
            continue;
        }
        let canon_path = match entry.path.canonicalize() {
            Ok(p) => p,
            Err(e) => {
                result
                    .failed
                    .push(format!("{file_label}：路径校验失败（{e}）"));
                continue;
            }
        };
        if !is_whitelisted_relative(&canon_home, &canon_path) {
            result
                .failed
                .push(format!("{file_label}：越界或不在白名单内，已拒绝删除"));
            continue;
        }
        match std::fs::remove_file(&canon_path) {
            Ok(()) => {
                result.deleted_count += 1;
                result.freed_bytes += entry.bytes;
            }
            Err(e) => {
                result.failed.push(format!("{file_label}：删除失败（{e}）"));
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn write_with_age(path: &Path, bytes: usize, age_days: u64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, vec![b'x'; bytes]).unwrap();
        let target_time = SystemTime::now() - Duration::from_secs(age_days * 86_400);
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(target_time).unwrap();
    }

    #[test]
    fn scans_only_halcyon_whitelist_and_ignores_external_backups() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        // 白名单备份
        write_with_age(
            &home.join("state_5.sqlite.bak-migration-20261201-1"),
            100,
            1,
        );
        write_with_age(
            &home.join("state_5.sqlite.bak-migration-20261202-2"),
            200,
            10,
        );
        write_with_age(
            &home.join("thread_history_1.sqlite.bak-projection-20261201-1"),
            50,
            2,
        );
        write_with_age(
            &home.join("sessions/2026/01/rollout-a.jsonl.bak-migration-20261201-1"),
            300,
            1,
        );
        write_with_age(
            &home.join("archived_sessions/rollout-b.jsonl.bak-slim-20261201-1"),
            400,
            15,
        );
        // 外部备份（严禁命中）
        write_with_age(&home.join("config.toml.bak-20261226-124111"), 999, 20);
        write_with_age(&home.join("plugins/foo/bar.bak-migration-1"), 999, 20);
        write_with_age(&home.join(".tmp/x.bak-slim-1"), 999, 20);
        write_with_age(&home.join("node_modules/pkg/y.bak-slim-1"), 999, 20);
        write_with_age(&home.join("sessions/other.bak-unknown-1"), 999, 20);

        let summary = scan_backups(home);
        assert_eq!(summary.total_count, 5);
        assert_eq!(summary.total_bytes, 1050);

        // KeepLatestPerFile(1): 只删 state_5 的较旧 1 份
        let preview = preview_cleanup(home, CleanupPolicy::KeepLatestPerFile { keep: 1 });
        assert_eq!(preview.match_count, 1);
        assert_eq!(preview.match_bytes, 200);

        // OlderThanDays(7): 删 state_5 10 天前与 archived 15 天前共 2 份
        let older = preview_cleanup(home, CleanupPolicy::OlderThanDays { days: 7 });
        assert_eq!(older.match_count, 2);
        assert_eq!(older.match_bytes, 600);
    }

    #[test]
    fn cleanup_blocks_on_pending_marker_or_executing_and_respects_policies() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let older = home.join("state_5.sqlite.bak-migration-old");
        let newer = home.join("state_5.sqlite.bak-migration-new");
        let external = home.join("config.toml.bak-20261226-124111");
        write_with_age(&older, 100, 10);
        write_with_age(&newer, 200, 1);
        write_with_age(&external, 300, 30);

        // 自动修复执行中 → fail closed
        let err =
            cleanup_backups(home, CleanupPolicy::KeepLatestPerFile { keep: 0 }, true).unwrap_err();
        assert!(err.contains("自动修复"));
        assert!(older.is_file() && newer.is_file());

        // pending 标记存在 → fail closed
        let marker = home.join("state_5.halcyon-migration.pending");
        fs::write(&marker, "pending").unwrap();
        let err =
            cleanup_backups(home, CleanupPolicy::KeepLatestPerFile { keep: 0 }, false).unwrap_err();
        assert!(err.contains("未完成的迁移标记"));
        assert!(older.is_file() && newer.is_file());
        fs::remove_file(&marker).unwrap();

        // KeepLatestPerFile(1) → 只删较旧 1 份，外部备份不受影响
        let res =
            cleanup_backups(home, CleanupPolicy::KeepLatestPerFile { keep: 1 }, false).unwrap();
        assert_eq!(res.deleted_count, 1);
        assert_eq!(res.freed_bytes, 100);
        assert!(res.failed.is_empty());
        assert!(!older.exists());
        assert!(newer.is_file());
        assert!(external.is_file());

        // KeepLatestPerFile(0) → 清空剩余 1 份白名单备份，外部备份仍保留
        let res2 =
            cleanup_backups(home, CleanupPolicy::KeepLatestPerFile { keep: 0 }, false).unwrap();
        assert_eq!(res2.deleted_count, 1);
        assert_eq!(res2.freed_bytes, 200);
        assert!(!newer.exists());
        assert!(external.is_file());
    }
}
