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
/// 索引必须完整：目录读取失败、分片首行不可读/超限/非合法 JSON 或缺少有效归属 ID 时显式 `Err`，
/// 绝不返回静默漏片的残缺索引放行删除；不存在的根目录、非分片备份文件（如 `.bak`/非 `.jsonl`）等明确无关节点正常跳过。
pub fn index_shard_paths_by_owner(
    codex_home: &Path,
) -> Result<HashMap<String, Vec<PathBuf>>, String> {
    let mut map: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut stack = Vec::new();
    for root in [
        crate::codex_paths::sessions_dir(codex_home),
        crate::codex_paths::archived_sessions_dir(codex_home),
    ] {
        match fs::metadata(&root) {
            Ok(m) if m.is_dir() => stack.push(root),
            Ok(_) => {
                return Err(
                    "会话目录路径存在但不是目录，无法完整建立备份分片索引，已中止删除".to_string(),
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                return Err(
                    "读取会话目录信息失败，无法完整建立备份分片索引，已中止删除".to_string()
                );
            }
        }
    }
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|_| {
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            format!("读取会话目录失败，无法完整建立备份分片索引，已中止删除：{name}")
        })?;
        for entry in entries {
            let entry = entry.map_err(|_| {
                "遍历会话目录项失败，无法完整建立备份分片索引，已中止删除".to_string()
            })?;
            let ft = entry.file_type().map_err(|_| {
                format!(
                    "读取目录项类型失败，无法完整建立备份分片索引，已中止删除：{}",
                    entry.file_name().to_string_lossy()
                )
            })?;
            let p = entry.path();
            if ft.is_dir() {
                stack.push(p);
                continue;
            }
            if !is_rollout_shard(&p) {
                continue;
            }
            let fname = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let first = crate::repair::read_shard_first_line_strict(&p).map_err(|e| match e {
                crate::repair::FirstLineReadError::TooLong => format!(
                    "会话分片首行超过 {} MiB 安全上限，无法完整建立备份分片索引，已中止以防漏备删除：{fname}",
                    crate::codex_paths::MAX_LINE_BYTES / (1024 * 1024)
                ),
                crate::repair::FirstLineReadError::Unreadable => format!(
                    "会话分片不可读或首行非完整 UTF-8，无法完整建立备份分片索引，已中止以防漏备删除：{fname}"
                ),
            })?;
            let record: Value = serde_json::from_str(&first).map_err(|_| {
                format!("会话分片首行 JSON 无法解析，无法确认归属，已中止以防漏备删除：{fname}")
            })?;
            let owner = record
                .get("payload")
                .and_then(|pl| {
                    pl.get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            pl.get("session_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        })
                })
                .map(str::to_string);
            let Some(owner) = owner else {
                return Err(format!(
                    "会话分片首行缺少有效任务归属 ID，无法确认归属，已中止以防漏备删除：{fname}"
                ));
            };
            map.entry(owner).or_default().push(p);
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
