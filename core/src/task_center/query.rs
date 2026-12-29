//! 任务中心查询入口：列表过滤、轻量元数据列表、详情查询与按任务分片路径索引。

use super::index::{build_inventory, build_inventory_with_images};
use super::{TaskDetail, TaskFilter, TaskSummary};
use crate::model_repair::open_state_db;
use crate::repair::is_rollout_shard;
use crate::rewrite::ModelInfo;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub(super) fn matches_filter(task: &TaskSummary, filter: &TaskFilter) -> bool {
    if task.archived && !filter.include_archived {
        return false;
    }
    if task.source == "guardian_review" && !filter.include_guardian_review {
        return false;
    }
    if let Some(provider) = filter
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all")
    {
        if task.model_provider.as_deref() != Some(provider) {
            return false;
        }
    }
    if let Some(status) = filter
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all")
    {
        let ok = match status {
            "healthy" => {
                task.provider_mismatch.is_none()
                    && task.model_mismatch.is_none()
                    && task.stale_roots_count == 0
                    && task.lineage_breaks_count == 0
                    && !task.has_complex_checkpoint
            }
            "complex" => task.has_complex_checkpoint,
            "has_images" => task.oversized_images > 0,
            "migratable" => task.can_migrate,
            "blocked" => task.provider_mismatch.is_some() && !task.can_migrate,
            "needs_repair" => {
                task.model_mismatch.is_some()
                    || task.stale_roots_count > 0
                    || task.lineage_breaks_count > 0
            }
            "archived" => task.archived,
            "cwd_missing" => task.cwd_exists == Some(false),
            _ => true,
        };
        if !ok {
            return false;
        }
    }
    if let Some(q) = filter
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let needle = q.to_ascii_lowercase();
        let hit = [
            Some(task.thread_id.as_str()),
            task.title.as_deref(),
            task.project.as_deref(),
            task.cwd.as_deref(),
            task.model.as_deref(),
            task.model_provider.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|field| field.to_ascii_lowercase().contains(&needle));
        if !hit {
            return false;
        }
    }
    true
}

pub(super) fn list_tasks_inner(
    codex_home: &Path,
    data_dir: Option<&Path>,
    info: Option<&ModelInfo>,
    filter: &TaskFilter,
) -> Vec<TaskSummary> {
    build_inventory(codex_home, info, data_dir)
        .into_iter()
        .map(|b| b.summary)
        .filter(|t| matches_filter(t, filter))
        .collect()
}

/// 元数据/子集入队轻量列表：与 `list_tasks` 共用 `build_one_task` 与 `resolve_parent_projects`，
/// 保证除 `oversized_images` 外的字段、排序与过滤完全一致；调用方不得读取 `oversized_images`
/// 或传入依赖该字段的 `status = "has_images"` 过滤。
pub(crate) fn list_tasks_meta(
    codex_home: &Path,
    info: Option<&ModelInfo>,
    filter: &TaskFilter,
) -> Vec<TaskSummary> {
    build_inventory_with_images(codex_home, info, None, false)
        .into_iter()
        .map(|b| b.summary)
        .filter(|t| matches_filter(t, filter))
        .collect()
}

/// 原始 DB 缓存列 `(model_provider, model)` 只读对照：仅用于“已是目标”no-op 的双证据核对，
/// 不作为当前源 provider/model 事实源（当前值统一取已解析的 `TaskSummary`）。
pub(crate) fn db_provider_model_map(
    codex_home: &Path,
) -> HashMap<String, (Option<String>, Option<String>)> {
    let sessions_root = crate::codex_paths::sessions_dir(codex_home);
    let Some((conn, columns)) = open_state_db(&sessions_root) else {
        return HashMap::new();
    };
    let p = if columns.contains("model_provider") {
        "model_provider"
    } else {
        "NULL"
    };
    let m = if columns.contains("model") {
        "model"
    } else {
        "NULL"
    };
    let mut out = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(&format!("SELECT id, {p}, {m} FROM threads")) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ),
            ))
        }) {
            for row in rows.flatten() {
                out.insert(row.0, row.1);
            }
        }
    }
    out
}

/// 列出 Codex 任务中心的任务摘要（纯只读，不读取 CXS 管理目录标记）。
pub fn list_tasks(
    codex_home: &Path,
    info: Option<&ModelInfo>,
    filter: &TaskFilter,
) -> Vec<TaskSummary> {
    list_tasks_inner(codex_home, None, info, filter)
}

/// 列出任务摘要，并按 CXS 删除标记过滤已成功删除任务的残留孤立分片。
pub fn list_tasks_with_data_dir(
    codex_home: &Path,
    data_dir: &Path,
    info: Option<&ModelInfo>,
    filter: &TaskFilter,
) -> Vec<TaskSummary> {
    list_tasks_inner(codex_home, Some(data_dir), info, filter)
}

pub(super) fn get_task_detail_inner(
    codex_home: &Path,
    data_dir: Option<&Path>,
    info: Option<&ModelInfo>,
    thread_id: &str,
) -> Result<TaskDetail, String> {
    let tid = crate::repair::parse_thread_id(thread_id);
    let built = build_inventory(codex_home, info, data_dir)
        .into_iter()
        .find(|b| b.summary.thread_id == tid)
        .ok_or_else(|| format!("未找到任务：{tid}"))?;
    let replay_error = built.active_shard_path.as_deref().and_then(|active| {
        let sessions_root = codex_home.join("sessions");
        crate::migration_history::inspect(&sessions_root, &tid, active).err()
    });
    Ok(TaskDetail {
        summary: built.summary,
        shard_files: built.shard_files,
        stale_roots: built.stale_roots,
        lineage_breaks: built.lineage_breaks,
        replay_error,
    })
}

/// 查询单个任务的只读详情（含分片列表、失效目录、血缘断链与回放检查误差）。
pub fn get_task_detail(
    codex_home: &Path,
    info: Option<&ModelInfo>,
    thread_id: &str,
) -> Result<TaskDetail, String> {
    get_task_detail_inner(codex_home, None, info, thread_id)
}

/// 查询单个任务的只读详情，并应用 CXS 删除标记过滤已成功删除的孤立残留。
pub fn get_task_detail_with_data_dir(
    codex_home: &Path,
    data_dir: &Path,
    info: Option<&ModelInfo>,
    thread_id: &str,
) -> Result<TaskDetail, String> {
    get_task_detail_inner(codex_home, Some(data_dir), info, thread_id)
}

/// 只读建立 owner → 全部物理分片路径索引（供删前备份与目录定位用）。
/// 任一 rollout 分片首行超过安全上限无法完整解析时显式 `Err`，绝不返回静默漏片的残缺索引。
pub fn index_shard_paths_by_owner(
    codex_home: &Path,
) -> Result<HashMap<String, Vec<PathBuf>>, String> {
    let mut map: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut stack = Vec::new();
    for root in [
        crate::codex_paths::sessions_dir(codex_home),
        crate::codex_paths::archived_sessions_dir(codex_home),
    ] {
        if root.is_dir() {
            stack.push(root);
        }
    }
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if is_rollout_shard(&p) {
                let first = match crate::repair::read_shard_first_line_strict(&p) {
                    Ok(first) => first,
                    Err(crate::repair::FirstLineReadError::TooLong) => {
                        let fname = p
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        return Err(format!(
                            "会话分片首行超过 {} MiB 安全上限，无法完整建立备份分片索引，已中止以防漏备删除：{fname}",
                            crate::codex_paths::MAX_LINE_BYTES / (1024 * 1024)
                        ));
                    }
                    Err(crate::repair::FirstLineReadError::Unreadable) => continue,
                };
                let Ok(record) = serde_json::from_str::<Value>(&first) else {
                    continue;
                };
                let owner = record
                    .get("payload")
                    .and_then(|pl| pl.get("id").or_else(|| pl.get("session_id")))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(owner) = owner {
                    map.entry(owner).or_default().push(p);
                }
            }
        }
    }
    for paths in map.values_mut() {
        paths.sort();
    }
    Ok(map)
}

/// 获取指定任务归属的全部分片路径；索引不完整（如超大首行）时返回 `Err` 而非残缺列表。
pub fn collect_thread_shard_paths(
    codex_home: &Path,
    thread_id: &str,
) -> Result<Vec<PathBuf>, String> {
    let tid = crate::repair::parse_thread_id(thread_id);
    let mut map = index_shard_paths_by_owner(codex_home)?;
    Ok(map.remove(&tid).unwrap_or_default())
}
