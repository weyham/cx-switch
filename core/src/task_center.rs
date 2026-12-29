//! Codex 任务中心只读盘点、安全备份与脱敏导出。
//!
//! 纪律边界：
//! - 本模块对 `state_5.sqlite`、`.codex-global-state.sqlite`、`sessions/` 与
//!   `archived_sessions/` 一律**只读**，绝不直接 `DELETE FROM state_5.sqlite`
//!   或手删会话分片；一切归档 / 取消归档 / 删除 / 重命名必须走官方
//!   `codex.exe app-server` JSON-RPC。
//! - 导出报告只包含元数据与诊断计数，绝不包含对话正文、凭据或本机用户主目录前缀。
//!
//! 职责拆分：本文件保留任务 DTO 与删前备份；分片/DB/盘点构建见 `index`，查询见 `query`，删除标记见 `tombstone`，脱敏导出见 `export`。

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

mod export;
mod index;
mod query;
mod tombstone;

#[cfg(test)]
mod tests;

pub use export::{export_tasks_report_csv, export_tasks_report_json};
pub use query::{
    collect_thread_shard_paths, get_task_detail, get_task_detail_with_data_dir,
    index_shard_paths_by_owner, list_tasks, list_tasks_with_data_dir,
};
pub(crate) use query::{db_provider_model_map, list_tasks_meta};
pub use tombstone::record_successful_deletes;

const MAX_SCAN_DECODED_BYTES: u64 = crate::codex_paths::MAX_SHARD_BYTES;

/// 任务中心列表过滤参数。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskFilter {
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub include_guardian_review: bool,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    /// `"all" | "migratable" | "blocked" | "needs_repair" | "archived" | "cwd_missing"`
    #[serde(default)]
    pub status: Option<String>,
}

/// 单个任务在列表页展示的只读盘点摘要。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSummary {
    pub thread_id: String,
    pub title: Option<String>,
    pub project: Option<String>,
    /// 项目归属来源：`assignment` / `state_db` / `parent`；仅按 cwd 目录名展示时为 None。
    #[serde(default)]
    pub project_source: Option<String>,
    /// 父任务 ID（子代理 spawn 父任务或 fork 来源任务）。
    #[serde(default)]
    pub parent_thread_id: Option<String>,
    pub cwd: Option<String>,
    pub cwd_exists: Option<bool>,
    pub model_provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    /// `"normal" | "subagent" | "guardian_review"`
    pub source: String,
    pub archived: bool,
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
    pub rollout_path: Option<String>,
    /// `".jsonl" | ".jsonl.zst" | "missing"`
    pub shard_format: String,
    pub shard_count: usize,
    pub total_bytes: u64,
    pub has_complex_checkpoint: bool,
    pub provider_mismatch: Option<String>,
    pub model_mismatch: Option<String>,
    /// `"missing"`（提供商不存在）/ `"unavailable"`（提供商失效）；合法时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_issue_kind: Option<String>,
    pub can_migrate: bool,
    pub migrate_block_reason: Option<String>,
    pub stale_roots_count: usize,
    pub lineage_breaks_count: usize,
    pub oversized_images: usize,
    pub is_parent_of_others: bool,
    /// 该任务最近一次实际用于上游响应的 Key 备注名（仅 label，无使用记录时为 None）。
    /// core 纯盘点填 None，由应用壳 list/detail 从共享记录补充；不进入 UnifiedTask。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_key_label: Option<String>,
}

/// 单个分片的只读元信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShardFileInfo {
    pub name: String,
    pub format: String,
    pub bytes: u64,
    pub in_archived_dir: bool,
}

/// 任务详情抽屉返回的完整只读诊断信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDetail {
    pub summary: TaskSummary,
    pub shard_files: Vec<ShardFileInfo>,
    pub stale_roots: Vec<String>,
    pub lineage_breaks: Vec<String>,
    pub replay_error: Option<String>,
}

fn valid_backup_thread_id(thread_id: &str) -> bool {
    !thread_id.is_empty()
        && thread_id.len() <= 128
        && thread_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("读取失败 {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取失败 {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// 删除前安全备份：将归属 `thread_id` 的全部分片复制到
/// `<data_dir>/deleted-backups/<yyyyMMdd-HHmmss>-<thread_id>/`，逐文件校验 SHA-256。
/// 任一文件缺失、越界或哈希不符立即返回 `Err`，调用方必须中止该任务的删除。
pub fn backup_thread_shards(
    data_dir: &Path,
    codex_home: &Path,
    thread_id: &str,
    shard_paths: &[PathBuf],
) -> Result<PathBuf, String> {
    if !valid_backup_thread_id(thread_id) {
        return Err(format!("任务 ID 包含非法字符，拒绝创建备份：{thread_id}"));
    }
    if shard_paths.is_empty() {
        return Err("未找到可备份的会话分片文件，已中止删除".to_string());
    }
    let allowed_roots: Vec<PathBuf> = crate::codex_paths::all_sessions_dirs(codex_home)
        .into_iter()
        .filter_map(|r| r.canonicalize().ok())
        .collect();
    if allowed_roots.is_empty() {
        return Err("会话目录不存在，无法校验并备份分片".to_string());
    }

    let mut verified_sources = Vec::with_capacity(shard_paths.len());
    for raw_path in shard_paths {
        let canonical = raw_path
            .canonicalize()
            .map_err(|_| format!("待备份分片不存在或不可读：{}", raw_path.display()))?;
        if !canonical.is_file() || !allowed_roots.iter().any(|root| canonical.starts_with(root)) {
            return Err(format!("拒绝备份会话目录外的文件：{}", raw_path.display()));
        }
        verified_sources.push(canonical);
    }

    let stamp = jiff::Zoned::now().strftime("%Y%m%d-%H%M%S").to_string();
    let backup_dir =
        crate::codex_paths::deleted_backups_dir(data_dir).join(format!("{stamp}-{thread_id}"));
    std::fs::create_dir_all(&backup_dir).map_err(|e| format!("创建备份目录失败：{e}"))?;

    let mut manifest_files = Vec::with_capacity(verified_sources.len());
    for src in &verified_sources {
        let file_name = src
            .file_name()
            .ok_or_else(|| "分片文件名无效".to_string())?
            .to_string_lossy()
            .to_string();
        let src_hash = sha256_file(src)?;
        let dst = backup_dir.join(&file_name);
        std::fs::copy(src, &dst).map_err(|e| format!("复制分片失败 ({file_name})：{e}"))?;
        let dst_hash = sha256_file(&dst)?;
        if src_hash != dst_hash {
            return Err(format!("备份校验失败（SHA-256 不一致）：{file_name}"));
        }
        let size = dst
            .metadata()
            .map_err(|e| format!("读取备份大小失败：{e}"))?
            .len();
        manifest_files.push(json!({
            "name": file_name,
            "bytes": size,
            "sha256": dst_hash,
        }));
    }

    let manifest = json!({
        "threadId": thread_id,
        "createdAt": stamp,
        "files": manifest_files,
    });
    let mut f = std::fs::File::create(backup_dir.join("manifest.json"))
        .map_err(|e| format!("写入备份清单失败：{e}"))?;
    f.write_all(
        serde_json::to_string_pretty(&manifest)
            .map_err(|e| e.to_string())?
            .as_bytes(),
    )
    .and_then(|_| f.sync_all())
    .map_err(|e| format!("落盘备份清单失败：{e}"))?;

    Ok(backup_dir)
}
