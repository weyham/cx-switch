//! Codex 任务中心只读盘点、安全备份与脱敏导出。
//!
//! 纪律边界：
//! - 本模块对 `state_5.sqlite`、`.codex-global-state.sqlite`、`sessions/` 与
//!   `archived_sessions/` 一律**只读**，绝不直接 `DELETE FROM state_5.sqlite`
//!   或手删会话分片；一切归档 / 取消归档 / 删除 / 重命名必须走官方
//!   `codex.exe app-server` JSON-RPC。
//! - 导出报告只包含元数据与诊断计数，绝不包含对话正文、凭据或本机用户主目录前缀。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::model_repair::{
    evaluate_migration_eligibility, evaluate_provider_issue_and_model, has_migration_schema,
    is_guardian_review_payload, load_display_index, load_provider_registry_status, open_state_db,
    MigrationEligibilityInput, ProviderRegistryStatus, GUARDIAN_REVIEW_SOURCE,
};
use crate::repair::{
    is_compressed_shard, is_repairable_lineage_break, is_rollout_shard, read_history_base,
    shard_ref_id, shard_uncompressed_len,
};
use crate::rewrite::ModelInfo;

const MAX_SCAN_DECODED_BYTES: u64 = crate::codex_paths::MAX_SHARD_BYTES;
/// CXS 管理目录内的成功删除标记文件（只存排序去重后的 UUID 字符串数组）。
const TOMBSTONE_FILE: &str = "deleted-task-tombstones.json";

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

struct DbThreadRow {
    thread_id: String,
    title: Option<String>,
    name: Option<String>,
    project_id: Option<String>,
    cwd: Option<String>,
    model_provider: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    thread_source: Option<String>,
    archived: bool,
    created_at: Option<i64>,
    updated_at: Option<i64>,
    rollout_path: Option<String>,
    parent_id: Option<String>,
}

fn parent_from_source_json(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.pointer("/subagent/thread_spawn/parent_thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_shard_parent_id(payload: &Value) -> Option<String> {
    for pointer in [
        "/parent_thread_id",
        "/source/subagent/thread_spawn/parent_thread_id",
        "/forked_from_id",
    ] {
        if let Some(id) = payload
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_string());
        }
    }
    None
}

#[derive(Clone)]
struct HistoryBaseRef {
    parent_ref: String,
    end_byte_offset: u64,
    end_ordinal_exclusive: Option<u64>,
}

#[derive(Clone)]
struct ScannedShard {
    path: PathBuf,
    name: String,
    format: String,
    bytes: u64,
    in_archived_dir: bool,
    ref_id: Option<String>,
    owner_id: Option<String>,
    guardian: bool,
    cwd: Option<String>,
    /// 本分片中最新一条 `compacted` 检查点是否含复杂字段；`None` 表示该分片无 `compacted`。
    latest_checkpoint_complex: Option<bool>,
    oversized_images: usize,
    history_base_ref: Option<HistoryBaseRef>,
    parent_id: Option<String>,
    authority_provider: Option<String>,
    authority_model: Option<String>,
    turn_context_model: Option<String>,
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn read_optional_ts(row: &rusqlite::Row<'_>, idx: usize) -> Option<i64> {
    if let Ok(Some(n)) = row.get::<_, Option<i64>>(idx) {
        return Some(n);
    }
    if let Ok(Some(s)) = row.get::<_, Option<String>>(idx) {
        if let Ok(n) = s.trim().parse::<i64>() {
            return Some(n);
        }
        if let Ok(ts) = s.trim().parse::<jiff::Timestamp>() {
            return Some(ts.as_second());
        }
    }
    None
}

fn load_db_threads(sessions_root: &Path) -> (Vec<DbThreadRow>, bool, HashMap<String, String>) {
    let mut rows_out = Vec::new();
    let mut project_names = HashMap::new();
    let Some((conn, columns)) = open_state_db(sessions_root) else {
        return (rows_out, false, project_names);
    };
    let migration_schema = has_migration_schema(sessions_root, &columns);

    let has_projects: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'projects' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if has_projects {
        if let Ok(mut stmt) = conn.prepare("SELECT id, name FROM projects") {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            }) {
                for (id, name) in rows.flatten() {
                    if let Some(name) = non_empty(name) {
                        project_names.insert(id, name);
                    }
                }
            }
        }
    }

    let col = |name: &'static str| if columns.contains(name) { name } else { "NULL" };
    let sql = format!(
        "SELECT id, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM threads",
        col("title"),
        col("name"),
        col("project_id"),
        col("cwd"),
        col("model_provider"),
        col("model"),
        col("reasoning_effort"),
        col("thread_source"),
        col("archived"),
        col("created_at"),
        col("updated_at"),
        col("rollout_path"),
        col("attached_thread_parent_id"),
        col("source"),
    );
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(iter) = stmt.query_map([], |r| {
            Ok(DbThreadRow {
                thread_id: r.get::<_, String>(0)?,
                title: non_empty(r.get::<_, Option<String>>(1).ok().flatten()),
                name: non_empty(r.get::<_, Option<String>>(2).ok().flatten()),
                project_id: non_empty(r.get::<_, Option<String>>(3).ok().flatten()),
                cwd: non_empty(r.get::<_, Option<String>>(4).ok().flatten()),
                model_provider: non_empty(r.get::<_, Option<String>>(5).ok().flatten()),
                model: non_empty(r.get::<_, Option<String>>(6).ok().flatten()),
                reasoning_effort: non_empty(r.get::<_, Option<String>>(7).ok().flatten()),
                thread_source: non_empty(r.get::<_, Option<String>>(8).ok().flatten()),
                archived: r.get::<_, Option<bool>>(9).ok().flatten().unwrap_or(false),
                created_at: read_optional_ts(r, 10),
                updated_at: read_optional_ts(r, 11),
                rollout_path: non_empty(r.get::<_, Option<String>>(12).ok().flatten()),
                parent_id: non_empty(r.get::<_, Option<String>>(13).ok().flatten()).or_else(|| {
                    parent_from_source_json(r.get::<_, Option<String>>(14).ok().flatten())
                }),
            })
        }) {
            for row in iter.flatten() {
                rows_out.push(row);
            }
        }
    }
    (rows_out, migration_schema, project_names)
}

#[cfg(test)]
thread_local! {
    static TEST_SHARD_META_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_test_shard_meta_scans() {
    TEST_SHARD_META_SCANS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn test_shard_meta_scans() -> usize {
    TEST_SHARD_META_SCANS.with(std::cell::Cell::get)
}

fn scan_shard_metadata(path: &Path, in_archived_dir: bool) -> Option<ScannedShard> {
    scan_shard_metadata_inner(path, in_archived_dir, true)
}

fn scan_shard_metadata_inner(
    path: &Path,
    in_archived_dir: bool,
    include_images: bool,
) -> Option<ScannedShard> {
    #[cfg(test)]
    TEST_SHARD_META_SCANS.with(|c| c.set(c.get() + 1));
    let meta = std::fs::metadata(path).ok()?;
    let bytes = meta.len();
    let compressed = is_compressed_shard(path);
    let format = if compressed { ".jsonl.zst" } else { ".jsonl" }.to_string();
    let name = path.file_name()?.to_string_lossy().to_string();
    let ref_id = shard_ref_id(path);

    let file = std::fs::File::open(path).ok()?;
    let stream: Box<dyn Read> = if compressed {
        let mut decoder = zstd::stream::read::Decoder::new(file).ok()?;
        let _ = decoder.window_log_max(crate::codex_paths::ZSTD_WINDOW_LOG_MAX);
        Box::new(decoder.take(MAX_SCAN_DECODED_BYTES))
    } else {
        Box::new(file)
    };
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let mut line = Vec::new();
    let mut owner_id = None;
    let mut guardian = false;
    let mut cwd = None;
    let mut latest_checkpoint_complex = None;
    let mut history_base_ref = None;
    let mut parent_id = None;
    let mut first_line = true;
    let mut rollout_authority = crate::model_repair::RolloutAuthority::default();
    let mut turn_context_model: Option<String> = None;

    loop {
        line.clear();
        let Ok(n) = reader.read_until(b'\n', &mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        if first_line {
            first_line = false;
            if let Ok(record) = serde_json::from_slice::<Value>(&line) {
                let payload = &record["payload"];
                owner_id = payload
                    .get("id")
                    .or_else(|| payload.get("session_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                cwd = payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|s| !s.trim().is_empty());
                guardian = is_guardian_review_payload(payload);
                parent_id = extract_shard_parent_id(payload);
                if let (Some(base_ref), Some(end_off)) = (
                    payload
                        .pointer("/history_base/thread_id")
                        .and_then(Value::as_str),
                    payload
                        .pointer("/history_base/end_byte_offset")
                        .and_then(Value::as_u64),
                ) {
                    if !base_ref.is_empty() {
                        let end_ord = payload
                            .pointer("/history_base/end_ordinal_exclusive")
                            .and_then(Value::as_u64);
                        history_base_ref = Some(HistoryBaseRef {
                            parent_ref: base_ref.to_string(),
                            end_byte_offset: end_off,
                            end_ordinal_exclusive: end_ord,
                        });
                    }
                }
                rollout_authority.observe(&record, payload);
            }
            continue;
        }
        // 只对含关键标记的行做 JSON 解析（compacted / 权威设置 / turn_context），兼顾大文件性能。
        let has_compacted = line.windows(b"compacted".len()).any(|w| w == b"compacted");
        let has_settings = line
            .windows(b"thread_settings_applied".len())
            .any(|w| w == b"thread_settings_applied");
        let has_turn_ctx = line
            .windows(b"turn_context".len())
            .any(|w| w == b"turn_context");
        if has_compacted || has_settings || has_turn_ctx {
            if let Ok(record) = serde_json::from_slice::<Value>(&line) {
                let record_type = record.get("type").and_then(Value::as_str).unwrap_or("");
                if has_compacted && record_type == "compacted" {
                    let payload = &record["payload"];
                    let is_complex =
                        crate::migration_history::is_unsupported_checkpoint_payload(payload);
                    latest_checkpoint_complex = Some(is_complex);
                }
                if has_settings {
                    rollout_authority.observe(&record, &record["payload"]);
                }
                if has_turn_ctx && record_type == "turn_context" {
                    if let Some(m) = record["payload"].pointer("/model").and_then(Value::as_str) {
                        turn_context_model = Some(m.to_string());
                    }
                }
            }
        }
    }

    // 未压缩分片补充 history_base（复用 repair::read_history_base 口径）与图片统计。
    let oversized_images = if compressed {
        0
    } else {
        if history_base_ref.is_none() {
            if let Some((base_ref, ord, off)) = read_history_base(path) {
                history_base_ref = Some(HistoryBaseRef {
                    parent_ref: base_ref,
                    end_byte_offset: off,
                    end_ordinal_exclusive: Some(ord),
                });
            }
        }
        if include_images {
            crate::repair::count_slimmable_images(path)
        } else {
            0
        }
    };

    Some(ScannedShard {
        path: path.to_path_buf(),
        name,
        format,
        bytes,
        in_archived_dir,
        ref_id,
        owner_id,
        guardian,
        cwd,
        latest_checkpoint_complex,
        oversized_images,
        history_base_ref,
        parent_id,
        authority_provider: rollout_authority.provider,
        authority_model: rollout_authority.model,
        turn_context_model,
    })
}

fn collect_all_shards(codex_home: &Path, include_images: bool) -> Vec<ScannedShard> {
    let mut shards = Vec::new();
    let mut stack = Vec::new();
    let sessions_root = crate::codex_paths::sessions_dir(codex_home);
    if sessions_root.is_dir() {
        stack.push((sessions_root, false));
    }
    let archived_root = crate::codex_paths::archived_sessions_dir(codex_home);
    if archived_root.is_dir() {
        stack.push((archived_root, true));
    }
    while let Some((dir, in_archived)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push((p, in_archived));
            } else if is_rollout_shard(&p) {
                let shard = if include_images {
                    scan_shard_metadata(&p, in_archived)
                } else {
                    scan_shard_metadata_inner(&p, in_archived, false)
                };
                if let Some(shard) = shard {
                    shards.push(shard);
                }
            }
        }
    }
    shards
}

fn classify_source(
    raw_source: Option<&str>,
    guardian_flag: bool,
    has_parent_identity: bool,
) -> String {
    if guardian_flag || raw_source == Some(GUARDIAN_REVIEW_SOURCE) {
        return "guardian_review".to_string();
    }
    if let Some(src) = raw_source {
        let lower = src.to_ascii_lowercase();
        if lower.contains("subagent") || lower.contains("child") {
            return "subagent".to_string();
        }
    }
    // `history_base` 只是分片血缘，普通任务续写/压缩分片同样具备；必须凭真实父身份字段判断子代理。
    if has_parent_identity {
        "subagent".to_string()
    } else {
        "normal".to_string()
    }
}

fn cwd_exists_opt(cwd: Option<&str>) -> Option<bool> {
    let raw = cwd?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return None;
    }
    match path.metadata() {
        Ok(m) => Some(m.is_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

fn path_matches(candidate: &Path, shard_path: &Path) -> bool {
    if candidate == shard_path {
        return true;
    }
    if let (Ok(a), Ok(b)) = (candidate.canonicalize(), shard_path.canonicalize()) {
        return a == b;
    }
    false
}

fn shard_matches_rollout_path(sessions_root: &Path, raw: &str, shard_path: &Path) -> bool {
    let p = Path::new(raw);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else if p.starts_with("sessions") {
        sessions_root
            .parent()
            .map(|h| h.join(p))
            .unwrap_or_else(|| sessions_root.join(p))
    } else {
        sessions_root.join(p)
    };
    if path_matches(&candidate, shard_path) {
        return true;
    }
    // 兼容 `.jsonl` 索引指向已压缩为 `.jsonl.zst` 的活动分片。
    if candidate.extension().is_some_and(|ext| ext == "jsonl") {
        if let Some(name) = candidate.file_name() {
            let mut zst_name = name.to_os_string();
            zst_name.push(".zst");
            return path_matches(&candidate.with_file_name(zst_name), shard_path);
        }
    }
    false
}

struct BuiltTask {
    summary: TaskSummary,
    shard_files: Vec<ShardFileInfo>,
    active_shard_path: Option<PathBuf>,
    stale_roots: Vec<String>,
    lineage_breaks: Vec<String>,
}

fn build_inventory(
    codex_home: &Path,
    info: Option<&ModelInfo>,
    data_dir: Option<&Path>,
) -> Vec<BuiltTask> {
    build_inventory_with_images(codex_home, info, data_dir, true)
}

fn build_inventory_with_images(
    codex_home: &Path,
    info: Option<&ModelInfo>,
    data_dir: Option<&Path>,
    include_images: bool,
) -> Vec<BuiltTask> {
    let sessions_root = crate::codex_paths::sessions_dir(codex_home);
    let display = load_display_index(&sessions_root);
    let (db_rows, migration_schema, project_names) = load_db_threads(&sessions_root);
    let assignment_projects = crate::model_repair::global_project_names(codex_home);
    let shards = collect_all_shards(codex_home, include_images);

    // 全局父分片引用表（优先按 `(owner_id, ref_id)` 隔离，未命中时回退全局表以兼容跨线程 fork）：
    // - is_parent_of_others：仅在存在不同 thread_id 引用时为 true，避免误标同线程续写分片；
    // - active_is_referenced_zst：任意子分片（含同线程）引用时均为 true。
    let mut shard_sizes: HashMap<String, u64> = HashMap::new();
    let mut shard_sizes_by_owner: HashMap<(String, String), u64> = HashMap::new();
    let mut shard_by_ref: HashMap<String, &ScannedShard> = HashMap::new();
    let mut shard_by_ref_by_owner: HashMap<(String, String), &ScannedShard> = HashMap::new();
    let mut referenced_parent_refs: HashMap<String, HashSet<String>> = HashMap::new();
    let mut by_owner: HashMap<String, Vec<&ScannedShard>> = HashMap::new();
    for s in &shards {
        if let Some(ref ref_id) = s.ref_id {
            if let Some(ref owner) = s.owner_id {
                shard_by_ref_by_owner
                    .entry((owner.clone(), ref_id.clone()))
                    .or_insert(s);
            }
            shard_by_ref.entry(ref_id.clone()).or_insert(s);
            if let Ok(len) = shard_uncompressed_len(&s.path) {
                if let Some(ref owner) = s.owner_id {
                    shard_sizes_by_owner
                        .entry((owner.clone(), ref_id.clone()))
                        .or_insert(len);
                }
                shard_sizes.entry(ref_id.clone()).or_insert(len);
            }
        }
        if let Some(ref base) = s.history_base_ref {
            let entry = referenced_parent_refs
                .entry(base.parent_ref.clone())
                .or_default();
            if let Some(ref owner) = s.owner_id {
                entry.insert(owner.clone());
            }
        }
        if let Some(ref owner) = s.owner_id {
            by_owner.entry(owner.clone()).or_default().push(s);
        }
    }

    let scan_halcyon = info.map(crate::model_repair::halcyon_models_from_info);
    let registry = load_provider_registry_status(codex_home, info, scan_halcyon.as_ref());
    let mut stale_map: HashMap<String, Vec<String>> = HashMap::new();
    for report in crate::roots_repair::scan_stale_roots(codex_home) {
        stale_map.insert(
            report.thread_id,
            report.stale.into_iter().map(|s| s.path).collect(),
        );
    }

    let mut db_ids = HashSet::new();
    let mut out = Vec::new();
    for row in db_rows {
        let tid = row.thread_id.clone();
        db_ids.insert(tid.clone());
        let owned = by_owner.remove(&tid).unwrap_or_default();
        out.push(build_one_task(
            &sessions_root,
            Some(row),
            tid,
            owned,
            migration_schema,
            &project_names,
            &assignment_projects,
            &display,
            &shard_sizes,
            &shard_sizes_by_owner,
            &shard_by_ref,
            &shard_by_ref_by_owner,
            &referenced_parent_refs,
            &mut stale_map,
            info,
            &registry,
        ));
    }

    // 兜底：若存在未写入 state_5.sqlite 的孤立分片，也只读纳入盘点；
    // 但本次通过官方删除成功、仍有残留分片的任务按删除标记过滤，不复活。
    // 标记只作用于孤立兜底分支：一旦同一 UUID 重新出现在 state_5 中，按新任务正常展示。
    let deleted_tombstones = data_dir.map(load_deleted_tombstones).unwrap_or_default();
    for (tid, owned) in by_owner {
        if db_ids.contains(&tid) || deleted_tombstones.contains(&tid.to_ascii_lowercase()) {
            continue;
        }
        out.push(build_one_task(
            &sessions_root,
            None,
            tid,
            owned,
            migration_schema,
            &project_names,
            &assignment_projects,
            &display,
            &shard_sizes,
            &shard_sizes_by_owner,
            &shard_by_ref,
            &shard_by_ref_by_owner,
            &referenced_parent_refs,
            &mut stale_map,
            info,
            &registry,
        ));
    }

    resolve_parent_projects(&mut out);

    out.sort_by(|a, b| {
        b.summary
            .updated_at
            .cmp(&a.summary.updated_at)
            .then_with(|| b.summary.created_at.cmp(&a.summary.created_at))
            .then_with(|| a.summary.thread_id.cmp(&b.summary.thread_id))
    });
    out
}

/// 按子分片 `history_base` 截止边界（`end_byte_offset` / `end_ordinal_exclusive`）
/// 只读扫描祖先分片截止点**之前**的最新一条 `compacted` 检查点。
/// 无法读取或截止边界非法时返回 `Err(())`，由调用方保守按复杂检查点保护。
fn scan_ancestor_checkpoint_complex(
    path: &Path,
    end_byte_offset: u64,
    end_ordinal_exclusive: Option<u64>,
) -> Result<Option<bool>, ()> {
    if end_byte_offset == 0 {
        return Err(());
    }
    let file = std::fs::File::open(path).map_err(|_| ())?;
    let stream: Box<dyn Read> = if is_compressed_shard(path) {
        let mut decoder = zstd::stream::read::Decoder::new(file).map_err(|_| ())?;
        let _ = decoder.window_log_max(crate::codex_paths::ZSTD_WINDOW_LOG_MAX);
        Box::new(decoder.take(MAX_SCAN_DECODED_BYTES))
    } else {
        Box::new(file)
    };
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let mut line = Vec::new();
    let mut consumed: u64 = 0;
    let mut latest = None;
    let mut first_line = true;

    loop {
        if consumed >= end_byte_offset {
            break;
        }
        line.clear();
        let n = reader.read_until(b'\n', &mut line).map_err(|_| ())?;
        if n == 0 {
            break;
        }
        let next_consumed = consumed.saturating_add(n as u64);
        if next_consumed > end_byte_offset {
            // 超出父分片截止字节偏移，不计入子分片可见前缀。
            break;
        }
        consumed = next_consumed;
        if first_line {
            first_line = false;
            continue;
        }
        if line.windows(b"compacted".len()).any(|w| w == b"compacted") {
            if let Ok(record) = serde_json::from_slice::<Value>(&line) {
                if record.get("type").and_then(Value::as_str) == Some("compacted") {
                    if let Some(end_ord) = end_ordinal_exclusive {
                        if record
                            .get("ordinal")
                            .and_then(Value::as_u64)
                            .is_some_and(|ord| ord >= end_ord)
                        {
                            break;
                        }
                    }
                    let payload = &record["payload"];
                    let is_complex =
                        crate::migration_history::is_unsupported_checkpoint_payload(payload);
                    latest = Some(is_complex);
                }
            }
        }
    }
    Ok(latest)
}

/// 按 `migration_history::plan_append` 的最新有效检查点语义判定：
/// 优先取活动分片自身的最新 `compacted`；仅当活动分片无 `compacted` 时才沿
/// `history_base` 截止点截断后向祖先回溯至最近一条检查点，并防环保护。
fn resolve_latest_checkpoint_complex(
    active_shard: Option<&ScannedShard>,
    owner_id: &str,
    shard_by_ref: &HashMap<String, &ScannedShard>,
    shard_by_ref_by_owner: &HashMap<(String, String), &ScannedShard>,
) -> bool {
    let Some(start) = active_shard else {
        return false;
    };
    let mut visited = HashSet::new();
    visited.insert(start.path.clone());
    if let Some(complex) = start.latest_checkpoint_complex {
        return complex;
    }
    let mut current_base = start.history_base_ref.as_ref();
    while let Some(base) = current_base {
        let Some(parent) = shard_by_ref_by_owner
            .get(&(owner_id.to_string(), base.parent_ref.clone()))
            .or_else(|| shard_by_ref.get(&base.parent_ref))
            .copied()
        else {
            break;
        };
        if !visited.insert(parent.path.clone()) {
            break;
        }
        match scan_ancestor_checkpoint_complex(
            &parent.path,
            base.end_byte_offset,
            base.end_ordinal_exclusive,
        ) {
            Ok(Some(complex)) => return complex,
            Ok(None) => current_base = parent.history_base_ref.as_ref(),
            Err(()) => return true,
        }
    }
    false
}

/// 父任务项目归属继承：仅在子任务自身无 assignment / state_db 归属时生效。
/// 父链向上最多回溯 8 层并防环；仅继承真实项目归属（不继承父任务 cwd 目录名兜底）。
fn resolve_parent_projects(out: &mut [BuiltTask]) {
    let by_tid: HashMap<String, usize> = out
        .iter()
        .enumerate()
        .map(|(i, b)| (b.summary.thread_id.clone(), i))
        .collect();
    let n = out.len();
    for i in 0..n {
        if out[i].summary.project_source.is_some() {
            continue;
        }
        let mut current = out[i].summary.parent_thread_id.clone();
        let mut hops = 0usize;
        let mut visited_ids = HashSet::new();
        visited_ids.insert(out[i].summary.thread_id.clone());
        while let Some(tid) = current.take() {
            if hops >= 8 || !visited_ids.insert(tid.clone()) {
                break;
            }
            hops += 1;
            let Some(&pidx) = by_tid.get(&tid) else { break };
            let p = &out[pidx].summary;
            match p.project_source.as_deref() {
                Some("assignment") | Some("state_db") | Some("parent") => {
                    if let Some(proj) = p.project.clone() {
                        out[i].summary.project = Some(proj);
                        out[i].summary.project_source = Some("parent".to_string());
                    }
                    break;
                }
                _ => {
                    current = p.parent_thread_id.clone();
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_one_task(
    sessions_root: &Path,
    db_row: Option<DbThreadRow>,
    thread_id: String,
    owned_shards: Vec<&ScannedShard>,
    migration_schema: bool,
    project_names: &HashMap<String, String>,
    assignment_projects: &HashMap<String, String>,
    display: &crate::model_repair::DisplayIndex,
    shard_sizes: &HashMap<String, u64>,
    shard_sizes_by_owner: &HashMap<(String, String), u64>,
    shard_by_ref: &HashMap<String, &ScannedShard>,
    shard_by_ref_by_owner: &HashMap<(String, String), &ScannedShard>,
    referenced_parent_refs: &HashMap<String, HashSet<String>>,
    stale_map: &mut HashMap<String, Vec<String>>,
    info: Option<&ModelInfo>,
    registry: &ProviderRegistryStatus,
) -> BuiltTask {
    let any_archived_shard = owned_shards.iter().any(|s| s.in_archived_dir);
    let guardian_flag = owned_shards.iter().any(|s| s.guardian);
    let total_bytes: u64 = owned_shards.iter().map(|s| s.bytes).sum();
    let shard_count = owned_shards.len();
    let raw_oversized: usize = owned_shards.iter().map(|s| s.oversized_images).sum();
    let oversized_images =
        raw_oversized.saturating_sub(crate::config::DEFAULT_IMAGE_SLIM_KEEP_RECENT);

    let rollout_path = db_row.as_ref().and_then(|r| r.rollout_path.clone());
    let active_shard = rollout_path
        .as_deref()
        .and_then(|rp| {
            owned_shards
                .iter()
                .find(|s| shard_matches_rollout_path(sessions_root, rp, &s.path))
                .copied()
        })
        .or_else(|| owned_shards.iter().max_by_key(|s| s.bytes).copied());
    let has_complex_checkpoint = resolve_latest_checkpoint_complex(
        active_shard,
        &thread_id,
        shard_by_ref,
        shard_by_ref_by_owner,
    );

    let shard_format = match active_shard {
        Some(s) => s.format.clone(),
        None => "missing".to_string(),
    };
    let is_parent_of_others = owned_shards.iter().any(|s| {
        s.ref_id
            .as_deref()
            .and_then(|r| referenced_parent_refs.get(r))
            .is_some_and(|owners| owners.iter().any(|o| o != &thread_id))
    });
    let active_is_referenced_zst = active_shard.is_some_and(|s| {
        s.format == ".jsonl.zst"
            && s.ref_id
                .as_deref()
                .and_then(|r| referenced_parent_refs.get(r))
                .is_some_and(|owners| !owners.is_empty())
    });

    let mut lineage_breaks = Vec::new();
    for s in &owned_shards {
        if let Some(ref base) = s.history_base_ref {
            let parent_size = shard_sizes_by_owner
                .get(&(thread_id.clone(), base.parent_ref.clone()))
                .or_else(|| shard_sizes.get(&base.parent_ref))
                .copied();
            if is_repairable_lineage_break(
                s.format == ".jsonl.zst",
                base.end_byte_offset,
                parent_size,
            ) {
                lineage_breaks.push(format!(
                    "{} -> {} (offset-past-parent)",
                    s.name, base.parent_ref
                ));
            }
        }
    }

    let raw_source = db_row
        .as_ref()
        .and_then(|r| r.thread_source.as_deref())
        .or_else(|| display.sources.get(&thread_id).map(String::as_str));
    let parent_thread_id = db_row
        .as_ref()
        .and_then(|r| r.parent_id.clone())
        .or_else(|| active_shard.and_then(|s| s.parent_id.clone()))
        .or_else(|| owned_shards.iter().find_map(|s| s.parent_id.clone()));
    let source = classify_source(raw_source, guardian_flag, parent_thread_id.is_some());

    let archived = db_row.as_ref().is_some_and(|r| r.archived) || any_archived_shard;
    let cwd = db_row
        .as_ref()
        .and_then(|r| r.cwd.clone())
        .or_else(|| active_shard.and_then(|s| s.cwd.clone()));
    let cwd_exists = cwd_exists_opt(cwd.as_deref());

    let title = db_row
        .as_ref()
        .and_then(|r| r.name.clone().or_else(|| r.title.clone()))
        .or_else(|| display.titles.get(&thread_id).cloned());
    let (project, project_source) = if let Some(name) = assignment_projects.get(&thread_id) {
        (Some(name.clone()), Some("assignment".to_string()))
    } else if let Some(name) = db_row
        .as_ref()
        .and_then(|r| r.project_id.as_deref())
        .and_then(|pid| project_names.get(pid))
    {
        (Some(name.clone()), Some("state_db".to_string()))
    } else {
        (display.projects.get(&thread_id).cloned(), None)
    };
    let db_model_provider = db_row.as_ref().and_then(|r| r.model_provider.clone());
    let db_model = db_row.as_ref().and_then(|r| r.model.clone());
    let reasoning_effort = db_row.as_ref().and_then(|r| r.reasoning_effort.clone());
    let created_at = db_row.as_ref().and_then(|r| r.created_at);
    let updated_at = db_row.as_ref().and_then(|r| r.updated_at);

    let eval_provider = crate::model_repair::resolve_task_provider_id(
        db_model_provider.as_deref(),
        active_shard.and_then(|s| s.authority_provider.as_deref()),
    );
    let eval_model = crate::model_repair::resolve_task_model_name(
        active_shard.and_then(|s| s.authority_model.as_deref()),
        active_shard.and_then(|s| s.turn_context_model.as_deref()),
        db_model.as_deref(),
    );
    let model_provider = eval_provider.map(str::to_string);
    let model = eval_model.map(str::to_string);
    let issue = evaluate_provider_issue_and_model(
        model_provider.as_deref(),
        model.as_deref(),
        registry,
        info,
    );
    let provider_mismatch = issue.provider_mismatch;
    let model_mismatch = issue.model_mismatch;
    let provider_issue_kind = issue.provider_issue_kind;

    let (can_migrate, migrate_block_reason) =
        evaluate_migration_eligibility(&MigrationEligibilityInput {
            thread_id: &thread_id,
            in_state_db: db_row.is_some(),
            migration_schema,
            archived,
            is_guardian_review: source == "guardian_review",
            has_active_shard: active_shard.is_some(),
            active_is_referenced_zst,
            has_complex_checkpoint,
            has_lineage_break: !lineage_breaks.is_empty(),
            source_provider: model_provider.as_deref(),
            info,
        });

    let stale_roots = stale_map.remove(&thread_id).unwrap_or_default();
    let mut shard_files: Vec<ShardFileInfo> = owned_shards
        .iter()
        .map(|s| ShardFileInfo {
            name: s.name.clone(),
            format: s.format.clone(),
            bytes: s.bytes,
            in_archived_dir: s.in_archived_dir,
        })
        .collect();
    shard_files.sort_by(|a, b| a.name.cmp(&b.name));

    BuiltTask {
        summary: TaskSummary {
            thread_id,
            title,
            project,
            project_source,
            parent_thread_id,
            cwd,
            cwd_exists,
            model_provider,
            model,
            reasoning_effort,
            source,
            archived,
            created_at,
            updated_at,
            rollout_path,
            shard_format,
            shard_count,
            total_bytes,
            has_complex_checkpoint,
            provider_mismatch,
            model_mismatch,
            provider_issue_kind,
            can_migrate,
            migrate_block_reason,
            stale_roots_count: stale_roots.len(),
            lineage_breaks_count: lineage_breaks.len(),
            oversized_images,
            is_parent_of_others,
            recent_key_label: None,
        },
        shard_files,
        active_shard_path: active_shard.map(|s| s.path.clone()),
        stale_roots,
        lineage_breaks,
    }
}

fn matches_filter(task: &TaskSummary, filter: &TaskFilter) -> bool {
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

fn tombstone_file(data_dir: &Path) -> PathBuf {
    data_dir.join(TOMBSTONE_FILE)
}

fn normalize_tombstone_id(raw: &str) -> Option<String> {
    let parsed = crate::repair::parse_thread_id(raw);
    uuid::Uuid::parse_str(&parsed).ok().map(|u| u.to_string())
}

/// 读取删除标记（文件缺失、JSON 非法或类型不符时静默回退为空集合，不阻断只读盘点）。
fn load_deleted_tombstones(data_dir: &Path) -> HashSet<String> {
    let Ok(text) = fs::read_to_string(tombstone_file(data_dir)) else {
        return HashSet::new();
    };
    match serde_json::from_str::<Vec<Value>>(&text) {
        Ok(items) => items
            .iter()
            .filter_map(Value::as_str)
            .filter_map(normalize_tombstone_id)
            .collect(),
        Err(_) => {
            log::warn!("任务删除标记文件格式无效，已按空标记处理");
            HashSet::new()
        }
    }
}

/// 对官方删除成功（`Done`）的任务持久化 CXS 删除标记。
///
/// 只记录 `Done` 项；`Failed` / `Aborted` 项既不写标记也不创建标记文件。
/// 文件格式为排序去重后的 UUID 字符串 JSON 数组，不含路径、标题或正文。
/// 返回本次新增加的标记数量（重复记录幂等，不重复改写文件）。
pub fn record_successful_deletes(
    data_dir: &Path,
    outcomes: &[crate::appserver::BatchItemOutcome],
) -> Result<usize, String> {
    let mut done_ids: HashSet<String> = outcomes
        .iter()
        .filter(|o| o.status == crate::appserver::BatchItemStatus::Done)
        .filter_map(|o| normalize_tombstone_id(&o.thread_id))
        .collect();
    if done_ids.is_empty() {
        return Ok(0);
    }
    let existing = load_deleted_tombstones(data_dir);
    let before = existing.len();
    let mut merged = existing;
    merged.extend(done_ids.drain());
    let added = merged.len().saturating_sub(before);
    let path = tombstone_file(data_dir);
    if added == 0 && path.is_file() {
        return Ok(0);
    }
    let mut sorted: Vec<String> = merged.into_iter().collect();
    sorted.sort();
    let text =
        serde_json::to_string_pretty(&sorted).map_err(|_| "序列化任务删除标记失败".to_string())?;
    fs::create_dir_all(data_dir).map_err(|_| "无法创建管理数据目录".to_string())?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text).map_err(|_| "写入任务删除标记失败".to_string())?;
    fs::rename(&tmp, &path).map_err(|_| "保存任务删除标记失败".to_string())?;
    Ok(added)
}

fn list_tasks_inner(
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

fn get_task_detail_inner(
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

/// 获取指定任务在 `codex_home` 内归属的全部物理分片路径（供删前备份与目录定位用）。
pub fn index_shard_paths_by_owner(codex_home: &Path) -> HashMap<String, Vec<PathBuf>> {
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
                let Ok(first) = crate::repair::read_shard_first_line(&p) else {
                    continue;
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
    map
}

pub fn collect_thread_shard_paths(codex_home: &Path, thread_id: &str) -> Vec<PathBuf> {
    let tid = crate::repair::parse_thread_id(thread_id);
    index_shard_paths_by_owner(codex_home)
        .remove(&tid)
        .unwrap_or_default()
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

/// 脱敏路径：剥离宿主绝对前缀，仅保留末尾目录名或相对占位，防止泄漏本机路径。
fn redact_path(raw: Option<&str>) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    let normalized = text.replace('\\', "/");
    if let Some(pos) = normalized.find("/.codex/") {
        return Some(format!(
            "<CODEX_HOME>{}",
            &normalized[pos + "/.codex".len()..]
        ));
    }
    if normalized.starts_with("sessions/") || normalized.starts_with("archived_sessions/") {
        return Some(format!("<CODEX_HOME>/{normalized}"));
    }
    let leaf = normalized
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim();
    if leaf.is_empty() {
        Some("<REDACTED>".to_string())
    } else {
        Some(format!("<DIR>/{leaf}"))
    }
}

/// 导出脱敏 JSON 报告（仅元数据与诊断标志，不含对话正文、凭据或本机用户路径）。
pub fn export_tasks_report_json(tasks: &[TaskSummary]) -> Result<String, String> {
    let rows: Vec<Value> = tasks
        .iter()
        .map(|t| {
            json!({
                "threadId": t.thread_id,
                "title": t.title,
                "project": t.project,
                "cwd": redact_path(t.cwd.as_deref()),
                "cwdExists": t.cwd_exists,
                "modelProvider": t.model_provider,
                "model": t.model,
                "reasoningEffort": t.reasoning_effort,
                "source": t.source,
                "archived": t.archived,
                "createdAt": t.created_at,
                "updatedAt": t.updated_at,
                "rolloutPath": redact_path(t.rollout_path.as_deref()),
                "shardFormat": t.shard_format,
                "shardCount": t.shard_count,
                "totalBytes": t.total_bytes,
                "hasComplexCheckpoint": t.has_complex_checkpoint,
                "providerMismatch": t.provider_mismatch,
                "providerIssueKind": t.provider_issue_kind,
                "modelMismatch": t.model_mismatch,
                "canMigrate": t.can_migrate,
                "migrateBlockReason": t.migrate_block_reason,
                "staleRootsCount": t.stale_roots_count,
                "lineageBreaksCount": t.lineage_breaks_count,
                "oversizedImages": t.oversized_images,
                "isParentOfOthers": t.is_parent_of_others,
                "projectSource": t.project_source,
                "parentThreadId": t.parent_thread_id,
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({ "tasks": rows })).map_err(|e| e.to_string())
}

fn csv_escape(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// 导出脱敏 CSV 报告（仅元数据与诊断标志，不含对话正文、凭据或本机用户路径）。
pub fn export_tasks_report_csv(tasks: &[TaskSummary]) -> String {
    let mut out = String::from(
        "threadId,title,project,cwd,cwdExists,modelProvider,model,reasoningEffort,source,archived,shardFormat,shardCount,totalBytes,hasComplexCheckpoint,canMigrate,migrateBlockReason,staleRootsCount,lineageBreaksCount,oversizedImages,isParentOfOthers\n",
    );
    for t in tasks {
        let fields = [
            t.thread_id.clone(),
            t.title.clone().unwrap_or_default(),
            t.project.clone().unwrap_or_default(),
            redact_path(t.cwd.as_deref()).unwrap_or_default(),
            t.cwd_exists.map(|b| b.to_string()).unwrap_or_default(),
            t.model_provider.clone().unwrap_or_default(),
            t.model.clone().unwrap_or_default(),
            t.reasoning_effort.clone().unwrap_or_default(),
            t.source.clone(),
            t.archived.to_string(),
            t.shard_format.clone(),
            t.shard_count.to_string(),
            t.total_bytes.to_string(),
            t.has_complex_checkpoint.to_string(),
            t.can_migrate.to_string(),
            t.migrate_block_reason.clone().unwrap_or_default(),
            t.stale_roots_count.to_string(),
            t.lineage_breaks_count.to_string(),
            t.oversized_images.to_string(),
            t.is_parent_of_others.to_string(),
        ];
        let line = fields
            .iter()
            .map(|f| csv_escape(f))
            .collect::<Vec<_>>()
            .join(",");
        out.push_str(&line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempWorkDir;
    use rusqlite::Connection;
    use std::fs;

    fn make_synthetic_env() -> (TempWorkDir, String, String, String, String, ModelInfo) {
        let dir = TempWorkDir::new("task-center");
        let sessions = dir.join("sessions");
        let archived = dir.join("archived_sessions");
        let valid_cwd = dir.join("workspace-demo");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archived).unwrap();
        fs::create_dir_all(&valid_cwd).unwrap();
        fs::write(
            dir.join("config.toml"),
            "model_provider = \"halcyon\"\nmodel = \"hcy-demo/m1\"\n\n[model_providers.halcyon]\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
        )
        .unwrap();

        let id_normal = uuid::Uuid::new_v4().to_string();
        let id_complex = uuid::Uuid::new_v4().to_string();
        let id_archived = uuid::Uuid::new_v4().to_string();
        let id_guardian = uuid::Uuid::new_v4().to_string();
        let id_child = uuid::Uuid::new_v4().to_string();

        // 正常任务分片（被子任务引用）
        let p_normal = sessions.join(format!("rollout-2026-01-01T00-00-00-{id_normal}.jsonl"));
        let normal_meta = json!({
            "type": "session_meta",
            "payload": { "id": id_normal, "cwd": valid_cwd.to_string_lossy() }
        });
        let normal_body = json!({
            "type": "response_item",
            "payload": { "type": "message", "role": "user", "content": [{"text": "SECRET_BODY_DO_NOT_EXPORT"}] }
        });
        let normal_bytes = format!("{normal_meta}\n{normal_body}\n");
        fs::write(&p_normal, &normal_bytes).unwrap();

        // 子任务分片（history_base 指向 normal）
        let p_child = sessions.join(format!("rollout-2026-01-01T00-01-00-{id_child}.jsonl"));
        let child_meta = json!({
            "type": "session_meta",
            "payload": {
                "id": id_child,
                "cwd": valid_cwd.to_string_lossy(),
                "history_base": { "thread_id": id_normal, "end_byte_offset": normal_bytes.len() }
            }
        });
        let child_bytes = format!("{child_meta}\n");
        fs::write(&p_child, &child_bytes).unwrap();

        // 同线程续写分片（history_base 指向同 thread_id 的根分片，不应误标 is_parent_of_others）
        let p_child_cont =
            sessions.join(format!("rollout-2026-01-01T00-02-00-{id_child}_cont.jsonl"));
        let child_cont_meta = json!({
            "type": "session_meta",
            "payload": {
                "id": id_child,
                "cwd": valid_cwd.to_string_lossy(),
                "history_base": { "thread_id": id_child, "end_byte_offset": child_bytes.len() }
            }
        });
        fs::write(&p_child_cont, format!("{child_cont_meta}\n")).unwrap();

        // 含复杂检查点的压缩分片（.jsonl.zst）
        let p_complex = sessions.join(format!(
            "rollout-2026-01-01T00-03-00-{id_complex}.jsonl.zst"
        ));
        let complex_plain = format!(
            "{}\n{}\n",
            json!({"type": "session_meta", "payload": {"id": id_complex, "cwd": valid_cwd.to_string_lossy()}}),
            json!({"type": "compacted", "payload": {"retained_context": {"x": 1}}})
        );
        let complex_zst = zstd::stream::encode_all(complex_plain.as_bytes(), 1).unwrap();
        fs::write(&p_complex, complex_zst).unwrap();

        // 已归档分片
        let p_archived = archived.join(format!("rollout-2026-01-01T00-04-00-{id_archived}.jsonl"));
        fs::write(
            &p_archived,
            format!(
                "{}\n",
                json!({"type": "session_meta", "payload": {"id": id_archived, "cwd": valid_cwd.to_string_lossy()}})
            ),
        )
        .unwrap();

        // 自动审查分片
        let p_guardian = sessions.join(format!("rollout-2026-01-01T00-05-00-{id_guardian}.jsonl"));
        fs::write(
            &p_guardian,
            format!(
                "{}\n",
                json!({"type": "session_meta", "payload": {"id": id_guardian, "thread_source": GUARDIAN_REVIEW_SOURCE}})
            ),
        )
        .unwrap();

        // state_5.sqlite
        let conn = Connection::open(dir.join("state_5.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT);
             INSERT INTO projects VALUES ('p1', 'demo-project');
             CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                title TEXT,
                name TEXT,
                project_id TEXT,
                cwd TEXT,
                model_provider TEXT,
                model TEXT,
                reasoning_effort TEXT,
                thread_source TEXT,
                archived INTEGER,
                created_at INTEGER,
                updated_at INTEGER,
                rollout_path TEXT
             );",
        )
        .unwrap();
        let insert = |id: &str,
                      name: &str,
                      provider: &str,
                      model: &str,
                      source: Option<&str>,
                      archived_flag: i32,
                      updated: i64,
                      rpath: &str| {
            conn.execute(
                "INSERT INTO threads VALUES (?1,?2,?2,'p1',?3,?4,?5,'high',?6,?7,?8,?8,?9)",
                rusqlite::params![
                    id,
                    name,
                    valid_cwd.to_string_lossy().to_string(),
                    provider,
                    model,
                    source,
                    archived_flag,
                    updated,
                    rpath
                ],
            )
            .unwrap();
        };
        insert(
            &id_normal,
            "普通任务",
            "openai",
            "gpt-5",
            None,
            0,
            1000,
            &format!("sessions/rollout-2026-01-01T00-00-00-{id_normal}.jsonl"),
        );
        insert(
            &id_complex,
            "复杂检查点任务",
            "openai",
            "gpt-5",
            None,
            0,
            900,
            &format!("sessions/rollout-2026-01-01T00-03-00-{id_complex}.jsonl.zst"),
        );
        insert(
            &id_child,
            "子任务",
            "halcyon",
            "hcy-demo/m1",
            Some("subagent"),
            0,
            800,
            &format!("sessions/rollout-2026-01-01T00-02-00-{id_child}_cont.jsonl"),
        );
        insert(
            &id_archived,
            "已归档任务",
            "openai",
            "gpt-5",
            None,
            1,
            700,
            &format!("archived_sessions/rollout-2026-01-01T00-04-00-{id_archived}.jsonl"),
        );
        insert(
            &id_guardian,
            "自动审查任务",
            "openai",
            "gpt-5",
            Some(GUARDIAN_REVIEW_SOURCE),
            0,
            600,
            &format!("sessions/rollout-2026-01-01T00-05-00-{id_guardian}.jsonl"),
        );

        let info = ModelInfo {
            default_provider: "halcyon".to_string(),
            default_model: "hcy-demo/m1".to_string(),
            available_models: ["hcy-demo/m1".to_string()].into_iter().collect(),
        };
        (dir, id_normal, id_complex, id_archived, id_guardian, info)
    }

    #[test]
    fn inventory_filters_and_detects_parent_and_complex_checkpoint() {
        let (dir, id_normal, id_complex, id_archived, id_guardian, info) = make_synthetic_env();
        let default_list = list_tasks(&dir, Some(&info), &TaskFilter::default());
        let ids: Vec<&str> = default_list.iter().map(|t| t.thread_id.as_str()).collect();
        assert!(ids.contains(&id_normal.as_str()));
        assert!(ids.contains(&id_complex.as_str()));
        assert!(!ids.contains(&id_archived.as_str()), "默认排除归档任务");
        assert!(!ids.contains(&id_guardian.as_str()), "默认排除自动审查任务");

        let normal = default_list
            .iter()
            .find(|t| t.thread_id == id_normal)
            .unwrap();
        assert!(
            normal.is_parent_of_others,
            "应识别被子任务 history_base 引用"
        );
        assert!(normal.can_migrate);
        assert_eq!(normal.migrate_block_reason, None);
        assert_eq!(normal.project.as_deref(), Some("demo-project"));

        let child = default_list
            .iter()
            .find(|t| t.source == "subagent")
            .unwrap();
        assert!(
            !child.is_parent_of_others,
            "同线程续写分片不应误标为被其他任务引用"
        );

        let complex = default_list
            .iter()
            .find(|t| t.thread_id == id_complex)
            .unwrap();
        assert!(complex.has_complex_checkpoint);
        assert_eq!(complex.shard_format, ".jsonl.zst");
        assert!(!complex.can_migrate);
        assert!(complex
            .migrate_block_reason
            .as_deref()
            .is_some_and(|r| r.contains("复杂检查点")));

        // 显式开启归档与自动审查过滤后可见
        let all = list_tasks(
            &dir,
            Some(&info),
            &TaskFilter {
                include_archived: true,
                include_guardian_review: true,
                ..Default::default()
            },
        );
        assert!(all.iter().any(|t| t.thread_id == id_archived));
        assert!(all.iter().any(|t| t.thread_id == id_guardian));
    }

    #[test]
    fn backup_thread_shards_verifies_sha256_and_rejects_escape() {
        let (dir, id_normal, ..) = make_synthetic_env();
        let data_dir = dir.join("cxs-data");
        let shards = collect_thread_shard_paths(&dir, &id_normal);
        assert_eq!(shards.len(), 1);
        let backup_dir = backup_thread_shards(&data_dir, &dir, &id_normal, &shards).unwrap();
        assert!(backup_dir.join("manifest.json").is_file());
        let manifest: Value =
            serde_json::from_slice(&fs::read(backup_dir.join("manifest.json")).unwrap()).unwrap();
        let expected_hash = sha256_file(&shards[0]).unwrap();
        assert_eq!(
            manifest["files"][0]["sha256"].as_str(),
            Some(expected_hash.as_str())
        );

        // 缺失文件或会话目录外文件必须返回 Err
        assert!(backup_thread_shards(&data_dir, &dir, &id_normal, &[]).is_err());
        let outside = dir.join("outside.jsonl");
        fs::write(&outside, "x").unwrap();
        assert!(backup_thread_shards(&data_dir, &dir, &id_normal, &[outside]).is_err());
    }

    #[test]
    fn exports_are_redacted_and_omit_message_bodies_and_host_paths() {
        let (dir, _id_normal, _id_complex, _id_archived, _id_guardian, info) = make_synthetic_env();
        let tasks = list_tasks(&dir, Some(&info), &TaskFilter::default());
        let json_out = export_tasks_report_json(&tasks).unwrap();
        let csv_out = export_tasks_report_csv(&tasks);
        let host_prefix = dir.to_string_lossy().to_string();
        assert!(!json_out.contains("SECRET_BODY_DO_NOT_EXPORT"));
        assert!(!csv_out.contains("SECRET_BODY_DO_NOT_EXPORT"));
        assert!(!json_out.contains(&host_prefix));
        assert!(!csv_out.contains(&host_prefix));
        assert!(json_out.contains("<DIR>/workspace-demo"));
        assert!(csv_out.contains("<DIR>/workspace-demo"));
    }

    #[test]
    fn latest_checkpoint_complex_follows_active_then_ancestors_with_cycle_guard() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();

        let write_shard = |name: &str, lines: &[Value]| -> PathBuf {
            let p = sessions.join(name);
            let mut body = String::new();
            for line in lines {
                body.push_str(&serde_json::to_string(line).unwrap());
                body.push('\n');
            }
            fs::write(&p, body).unwrap();
            p
        };

        let meta = |id: &str, base: Option<(&str, u64, Option<u64>)>| {
            let mut payload = json!({ "id": id, "cwd": "/workspace/demo" });
            if let Some((parent_ref, off, ord)) = base {
                let mut hb = json!({
                    "thread_id": parent_ref,
                    "end_byte_offset": off
                });
                if let Some(end_ord) = ord {
                    hb["end_ordinal_exclusive"] = json!(end_ord);
                }
                payload["history_base"] = hb;
            }
            json!({ "type": "session_meta", "payload": payload })
        };
        let complex_cp = json!({ "type": "compacted", "payload": { "message": "", "retained_context": {"k": 1} } });
        let clean_cp = json!({ "type": "compacted", "payload": { "message": "" } });

        // 1. 活动分片早期复杂 → 后续干净 = false
        let s1 = scan_shard_metadata(
            &write_shard(
                "rollout-2026-01-01T00-00-01-t1.jsonl",
                &[meta("t1", None), complex_cp.clone(), clean_cp.clone()],
            ),
            false,
        )
        .unwrap();
        assert_eq!(s1.latest_checkpoint_complex, Some(false));
        assert!(!resolve_latest_checkpoint_complex(
            Some(&s1),
            "t1",
            &HashMap::new(),
            &HashMap::new()
        ));

        // 2. 祖先复杂 → 活动分片有干净检查点 = false
        let parent_c_path = write_shard(
            "rollout-2026-01-01T00-00-02-parentc.jsonl",
            &[meta("parentc", None), complex_cp.clone()],
        );
        let parent_c_len = fs::metadata(&parent_c_path).unwrap().len();
        let parent_c = scan_shard_metadata(&parent_c_path, false).unwrap();
        let child_clean = scan_shard_metadata(
            &write_shard(
                "rollout-2026-01-01T00-00-03-parentc_clean.jsonl",
                &[
                    meta("parentc", Some(("parentc", parent_c_len, None))),
                    clean_cp.clone(),
                ],
            ),
            false,
        )
        .unwrap();
        let mut by_ref = HashMap::new();
        by_ref.insert("parentc".to_string(), &parent_c);
        assert!(!resolve_latest_checkpoint_complex(
            Some(&child_clean),
            "parentc",
            &by_ref,
            &HashMap::new()
        ));

        // 3. 祖先在分叉点前复杂 → 活动分片无检查点 = true
        let child_empty = scan_shard_metadata(
            &write_shard(
                "rollout-2026-01-01T00-00-04-parentc_empty.jsonl",
                &[meta("parentc", Some(("parentc", parent_c_len, None)))],
            ),
            false,
        )
        .unwrap();
        assert_eq!(child_empty.latest_checkpoint_complex, None);
        assert!(resolve_latest_checkpoint_complex(
            Some(&child_empty),
            "parentc",
            &by_ref,
            &HashMap::new()
        ));

        // 4. 活动分片最新仍复杂 = true
        assert!(resolve_latest_checkpoint_complex(
            Some(&parent_c),
            "parentc",
            &HashMap::new(),
            &HashMap::new()
        ));

        // 5. history_base 成环不死循环
        let cyc_a = scan_shard_metadata(
            &write_shard(
                "rollout-2026-01-01T00-00-05-cyca.jsonl",
                &[meta("cyca", Some(("cycb", 1024, None)))],
            ),
            false,
        )
        .unwrap();
        let cyc_b = scan_shard_metadata(
            &write_shard(
                "rollout-2026-01-01T00-00-06-cycb.jsonl",
                &[meta("cycb", Some(("cyca", 1024, None)))],
            ),
            false,
        )
        .unwrap();
        let mut cyc_map = HashMap::new();
        cyc_map.insert("cyca".to_string(), &cyc_a);
        cyc_map.insert("cycb".to_string(), &cyc_b);
        assert!(!resolve_latest_checkpoint_complex(
            Some(&cyc_a),
            "cyca",
            &cyc_map,
            &HashMap::new()
        ));

        // 6. 父分片分叉点之前干净、之后才出现复杂检查点 → 子任务为 false；
        //    分叉点包含复杂检查点 → true；非法偏移（0）保守返回 true。
        let line0 = format!("{}\n", serde_json::to_string(&meta("forkp", None)).unwrap());
        let line1 = format!(
            "{}\n",
            serde_json::to_string(&json!({
                "type": "compacted",
                "ordinal": 2280,
                "payload": { "message": "" }
            }))
            .unwrap()
        );
        let line2 = format!(
            "{}\n",
            serde_json::to_string(&json!({
                "type": "compacted",
                "ordinal": 2296,
                "payload": { "message": "", "retained_context": {"k": 1} }
            }))
            .unwrap()
        );
        let fork_parent_path = sessions.join("rollout-2026-01-01T00-00-07-forkp.jsonl");
        fs::write(&fork_parent_path, format!("{line0}{line1}{line2}")).unwrap();
        let before_complex_off = (line0.len() + line1.len()) as u64;
        let after_complex_off = (line0.len() + line1.len() + line2.len()) as u64;
        let fork_parent = scan_shard_metadata(&fork_parent_path, false).unwrap();
        assert_eq!(fork_parent.latest_checkpoint_complex, Some(true));
        let mut fork_map = HashMap::new();
        fork_map.insert("forkp".to_string(), &fork_parent);

        // 按字节偏移截止在复杂记录之前
        let child_before_bytes = scan_shard_metadata(
            &write_shard(
                "rollout-2026-01-01T00-00-08-forkp_before.jsonl",
                &[meta(
                    "forkp",
                    Some(("forkp", before_complex_off, Some(2290))),
                )],
            ),
            false,
        )
        .unwrap();
        assert!(!resolve_latest_checkpoint_complex(
            Some(&child_before_bytes),
            "forkp",
            &fork_map,
            &HashMap::new()
        ));

        // 即使字节偏移覆盖了整文件，ordinal >= 2290 仍截断
        let child_before_ord = scan_shard_metadata(
            &write_shard(
                "rollout-2026-01-01T00-00-09-forkp_ord.jsonl",
                &[meta(
                    "forkp",
                    Some(("forkp", after_complex_off, Some(2290))),
                )],
            ),
            false,
        )
        .unwrap();
        assert!(!resolve_latest_checkpoint_complex(
            Some(&child_before_ord),
            "forkp",
            &fork_map,
            &HashMap::new()
        ));

        // 分叉点在复杂检查点之后 → 应为 true
        let child_after = scan_shard_metadata(
            &write_shard(
                "rollout-2026-01-01T00-00-10-forkp_after.jsonl",
                &[meta(
                    "forkp",
                    Some(("forkp", after_complex_off, Some(2300))),
                )],
            ),
            false,
        )
        .unwrap();
        assert!(resolve_latest_checkpoint_complex(
            Some(&child_after),
            "forkp",
            &fork_map,
            &HashMap::new()
        ));

        // 非法截止偏移 0 → 保守返回 true
        let child_bad = scan_shard_metadata(
            &write_shard(
                "rollout-2026-01-01T00-00-11-forkp_bad.jsonl",
                &[meta("forkp", Some(("forkp", 0, None)))],
            ),
            false,
        )
        .unwrap();
        assert!(resolve_latest_checkpoint_complex(
            Some(&child_bad),
            "forkp",
            &fork_map,
            &HashMap::new()
        ));

        // 7. 复用 migration_history::is_unsupported_checkpoint_payload：已知结构为 false，未知键为 true。
        let known_cp = json!({
            "type": "compacted",
            "payload": {
                "message": "",
                "retained_context": { "user_messages": [], "next_order": 1 },
                "guardian_history": [{ "type": "message", "role": "user", "content": [] }],
                "resume_metadata": { "multi_agent_version": 2, "dynamic_tools": [] }
            }
        });
        let s_known = scan_shard_metadata(
            &write_shard(
                "rollout-2026-01-01T00-00-12-known.jsonl",
                &[meta("known", None), known_cp],
            ),
            false,
        )
        .unwrap();
        assert_eq!(s_known.latest_checkpoint_complex, Some(false));
        assert!(!resolve_latest_checkpoint_complex(
            Some(&s_known),
            "known",
            &HashMap::new(),
            &HashMap::new()
        ));
    }

    #[test]
    fn task_filter_status_matches_healthy_needs_repair_and_complex() {
        let (dir, id_normal, id_complex, .., info) = make_synthetic_env();
        let healthy = list_tasks(
            &dir,
            Some(&info),
            &TaskFilter {
                status: Some("healthy".to_string()),
                ..Default::default()
            },
        );
        assert!(healthy.iter().any(|t| t.thread_id == id_normal));
        assert!(!healthy.iter().any(|t| t.thread_id == id_complex));

        let complex = list_tasks(
            &dir,
            Some(&info),
            &TaskFilter {
                status: Some("complex".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(complex.len(), 1);
        assert_eq!(complex[0].thread_id, id_complex);

        let needs_repair = list_tasks(
            &dir,
            Some(&info),
            &TaskFilter {
                status: Some("needs_repair".to_string()),
                ..Default::default()
            },
        );
        assert!(!needs_repair.iter().any(|t| t.thread_id == id_normal));
        assert!(!needs_repair.iter().any(|t| t.thread_id == id_complex));

        // 验证 has_images 筛选与 needs_repair / healthy 解耦。
        let mut pure_img = TaskSummary {
            thread_id: "img-only".to_string(),
            title: None,
            project: None,
            project_source: None,
            parent_thread_id: None,
            cwd: None,
            cwd_exists: None,
            model_provider: Some("openai".to_string()),
            model: Some("gpt-5".to_string()),
            reasoning_effort: None,
            source: "normal".to_string(),
            archived: false,
            created_at: None,
            updated_at: None,
            rollout_path: None,
            shard_format: ".jsonl".to_string(),
            shard_count: 1,
            total_bytes: 1024,
            has_complex_checkpoint: false,
            provider_mismatch: None,
            model_mismatch: None,
            provider_issue_kind: None,
            can_migrate: false,
            migrate_block_reason: None,
            stale_roots_count: 0,
            lineage_breaks_count: 0,
            oversized_images: 2,
            is_parent_of_others: false,
            recent_key_label: None,
        };
        let json_none = serde_json::to_value(&pure_img).unwrap();
        assert!(json_none.get("recentKeyLabel").is_none());
        let back: TaskSummary = serde_json::from_value(json_none).unwrap();
        assert_eq!(back.recent_key_label, None);
        pure_img.recent_key_label = Some("备用 Key".to_string());
        let json_some = serde_json::to_value(&pure_img).unwrap();
        assert_eq!(json_some["recentKeyLabel"], "备用 Key");
        assert!(json_some.get("recent_key_label").is_none());
        let back_some: TaskSummary = serde_json::from_value(json_some).unwrap();
        assert_eq!(back_some.recent_key_label.as_deref(), Some("备用 Key"));
        pure_img.recent_key_label = None;
        assert!(matches_filter(
            &pure_img,
            &TaskFilter {
                status: Some("has_images".to_string()),
                ..Default::default()
            }
        ));
        assert!(matches_filter(
            &pure_img,
            &TaskFilter {
                status: Some("healthy".to_string()),
                ..Default::default()
            }
        ));
        assert!(!matches_filter(
            &pure_img,
            &TaskFilter {
                status: Some("needs_repair".to_string()),
                ..Default::default()
            }
        ));
        pure_img.oversized_images = 0;
        assert!(!matches_filter(
            &pure_img,
            &TaskFilter {
                status: Some("has_images".to_string()),
                ..Default::default()
            }
        ));
    }

    #[test]
    fn shard_matches_zst_owner_isolation_and_schema_version_gate() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let sessions = crate::codex_paths::sessions_dir(home);
        std::fs::create_dir_all(&sessions).unwrap();

        let id_a = "019b0000-0000-7000-8000-000000000001";
        let id_b = "019b0000-0000-7000-8000-000000000002";

        // 1) `.jsonl` 索引路径回退匹配 `.jsonl.zst`
        let zst_a = sessions.join(format!("rollout-2026-01-01T00-00-00-{id_a}_c1.jsonl.zst"));
        let parent_a_text = format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"id": id_a}})
        );
        std::fs::write(
            &zst_a,
            zstd::stream::encode_all(parent_a_text.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        assert!(shard_matches_rollout_path(
            &sessions,
            &format!("sessions/rollout-2026-01-01T00-00-00-{id_a}_c1.jsonl"),
            &zst_a
        ));

        // 2) 不同线程使用相同后缀 `_c1` 时按 owner 隔离，互不碰撞；且 `.zst` 子分片不计可修复血缘断链
        let child_a = sessions.join(format!("rollout-2026-01-01T00-01-00-{id_a}_child.jsonl"));
        std::fs::write(
            &child_a,
            format!(
                "{}\n",
                json!({"type": "session_meta", "payload": {"id": id_a, "history_base": {"thread_id": "c1", "end_byte_offset": 99999, "end_ordinal_exclusive": 1}}})
            ),
        )
        .unwrap();
        let parent_b = sessions.join(format!("rollout-2026-01-01T00-00-00-{id_b}_c1.jsonl"));
        let big_line = format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"id": id_b, "pad": "x".repeat(2048)}})
        );
        std::fs::write(&parent_b, &big_line).unwrap();
        let child_b = sessions.join(format!(
            "rollout-2026-01-01T00-01-00-{id_b}_child.jsonl.zst"
        ));
        let child_b_text = format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"id": id_b, "history_base": {"thread_id": "c1", "end_byte_offset": 99999, "end_ordinal_exclusive": 1}}})
        );
        std::fs::write(
            &child_b,
            zstd::stream::encode_all(child_b_text.as_bytes(), 3).unwrap(),
        )
        .unwrap();

        // 3) state_6.sqlite 下 has_migration_schema 为 false，can_migrate 必须为 false
        let db = rusqlite::Connection::open(home.join("state_6.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY, title TEXT, name TEXT, project_id TEXT, cwd TEXT,
                model_provider TEXT, model TEXT, reasoning_effort TEXT, thread_source TEXT,
                archived INTEGER, created_at INTEGER, updated_at INTEGER, rollout_path TEXT
            );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, 'A', 'A', NULL, NULL, 'custom', 'old', 'low', 'user', 0, 1, 2, ?2)",
            rusqlite::params![id_a, format!("sessions/rollout-2026-01-01T00-00-00-{id_a}_c1.jsonl")],
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, 'B', 'B', NULL, NULL, 'custom', 'old', 'low', 'user', 0, 1, 2, ?2)",
            rusqlite::params![id_b, format!("sessions/rollout-2026-01-01T00-00-00-{id_b}_c1.jsonl")],
        )
        .unwrap();

        let info = ModelInfo {
            default_provider: "openai".to_string(),
            default_model: "gpt-5".to_string(),
            available_models: HashSet::from(["gpt-5".to_string()]),
        };
        let tasks = list_tasks(home, Some(&info), &TaskFilter::default());
        let ta = tasks.iter().find(|t| t.thread_id == id_a).unwrap();
        let tb = tasks.iter().find(|t| t.thread_id == id_b).unwrap();
        assert_eq!(ta.shard_format, ".jsonl.zst");
        assert_eq!(ta.lineage_breaks_count, 1);
        assert_eq!(tb.lineage_breaks_count, 0, "压缩子分片不计可修复血缘断链");
        assert!(
            !ta.can_migrate && !tb.can_migrate,
            "state_6.sqlite 必须禁止迁移"
        );
    }
    #[test]
    fn project_source_and_parent_thread_inheritance_follow_real_assignments_only() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();

        let gs_conn = Connection::open(home.join(".codex-global-state.sqlite")).unwrap();
        gs_conn
            .execute_batch(
                "CREATE TABLE settings (scope TEXT, key TEXT, value TEXT, PRIMARY KEY(scope, key));",
            )
            .unwrap();
        gs_conn
            .execute(
                "INSERT INTO settings VALUES ('global', 'local-projects', ?1)",
                [serde_json::to_string(
                    &json!([{"id": "pa", "name": "AssignedProj", "rootPaths": []}]),
                )
                .unwrap()],
            )
            .unwrap();
        gs_conn
            .execute(
                "INSERT INTO settings VALUES ('global', 'thread-project-assignments', ?1)",
                [serde_json::to_string(&json!({"t-assigned": {"projectId": "pa"}})).unwrap()],
            )
            .unwrap();
        drop(gs_conn);

        let cwd = tmp.path().join("cwd-folder-only-name");
        fs::create_dir_all(&cwd).unwrap();
        let make_rollout = |name: &str, id: &str, extra: Value| {
            let mut payload = json!({"id": id, "cwd": cwd.to_string_lossy()});
            for (k, v) in extra.as_object().unwrap() {
                payload[k] = v.clone();
            }
            let p = sessions.join(format!("rollout-2026-01-01T00-00-00-{name}.jsonl"));
            fs::write(
                &p,
                format!("{}\n", json!({"type":"session_meta","payload":payload})),
            )
            .unwrap();
            p
        };
        let p_a = make_rollout("a", "t-assigned", json!({}));
        let p_s = make_rollout("s", "t-state", json!({}));
        let p_c = make_rollout("c", "t-child", json!({"parent_thread_id": "t-assigned"}));
        let p_g = make_rollout(
            "g",
            "t-grand",
            json!({
                "source": {"subagent": {"thread_spawn": {"parent_thread_id": "t-child"}}}
            }),
        );
        let p_f = make_rollout("f", "t-fork", json!({"forked_from_id": "t-state"}));
        let p_u = make_rollout("u", "t-unassigned", json!({}));

        let conn = Connection::open(home.join("state_5.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT);
             INSERT INTO projects VALUES ('pdb', 'DbProj');
             CREATE TABLE threads (
                id TEXT PRIMARY KEY, name TEXT, project_id TEXT, cwd TEXT,
                model_provider TEXT, model TEXT, rollout_path TEXT, thread_source TEXT
             );",
        )
        .unwrap();
        let add_row = |tid: &str, pid: Option<&str>, src: Option<&str>, p: &std::path::Path| {
            conn.execute(
                "INSERT INTO threads VALUES (?1, ?1, ?2, ?3, 'openai', 'm', ?4, ?5)",
                rusqlite::params![tid, pid, cwd.to_string_lossy(), p.to_string_lossy(), src],
            )
            .unwrap();
        };
        add_row("t-assigned", Some("pdb"), None, &p_a);
        add_row("t-state", Some("pdb"), None, &p_s);
        add_row("t-child", None, Some("subagent"), &p_c);
        add_row("t-grand", None, Some("subagent"), &p_g);
        add_row("t-fork", None, None, &p_f);
        add_row("t-unassigned", None, None, &p_u);
        drop(conn);

        let tasks = list_tasks(
            home,
            None,
            &TaskFilter {
                include_guardian_review: true,
                ..Default::default()
            },
        );
        let find = |id: &str| tasks.iter().find(|t| t.thread_id == id).unwrap();

        // assignment 优先于 state_db project_id。
        assert_eq!(find("t-assigned").project.as_deref(), Some("AssignedProj"));
        assert_eq!(
            find("t-assigned").project_source.as_deref(),
            Some("assignment")
        );

        assert_eq!(find("t-state").project.as_deref(), Some("DbProj"));
        assert_eq!(find("t-state").project_source.as_deref(), Some("state_db"));

        assert_eq!(find("t-child").project_source.as_deref(), Some("parent"));
        assert_eq!(find("t-child").project.as_deref(), Some("AssignedProj"));
        assert_eq!(
            find("t-child").parent_thread_id.as_deref(),
            Some("t-assigned")
        );

        assert_eq!(find("t-grand").project_source.as_deref(), Some("parent"));
        assert_eq!(find("t-grand").project.as_deref(), Some("AssignedProj"));
        assert_eq!(find("t-grand").parent_thread_id.as_deref(), Some("t-child"));

        assert_eq!(find("t-fork").project.as_deref(), Some("DbProj"));
        assert_eq!(find("t-fork").project_source.as_deref(), Some("parent"));
        assert_eq!(find("t-fork").parent_thread_id.as_deref(), Some("t-state"));

        assert_eq!(find("t-unassigned").project, None);
        assert_eq!(find("t-unassigned").project_source, None);
        assert_eq!(find("t-unassigned").parent_thread_id, None);
    }

    fn s3_perf_fixture() -> (tempfile::TempDir, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\n\n[model_providers.halcyon]\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
        )
        .unwrap();
        let conn = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT);
             INSERT INTO projects VALUES ('p1', 'ProjOne');
             CREATE TABLE threads (
                id TEXT PRIMARY KEY, title TEXT, name TEXT, project_id TEXT, cwd TEXT,
                model_provider TEXT, model TEXT, reasoning_effort TEXT, thread_source TEXT,
                archived INTEGER, created_at INTEGER, updated_at INTEGER, rollout_path TEXT,
                source TEXT, attached_thread_parent_id TEXT
             );",
        )
        .unwrap();
        let tids: Vec<String> = (0..4).map(|_| uuid::Uuid::new_v4().to_string()).collect();
        let missing_cwd = home.join("definitely-missing-cwd");
        for (i, tid) in tids.iter().enumerate() {
            let cwd = if i == 2 {
                missing_cwd.clone()
            } else {
                home.to_path_buf()
            };
            let project_id = if i == 0 { Some("p1") } else { None };
            let parent = if i == 3 { Some(tids[0].as_str()) } else { None };
            let shard = home
                .join("sessions")
                .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
            let mut lines = vec![serde_json::json!({
                "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
                "payload": {"id": tid, "session_id": tid, "model_provider": "halcyon", "cwd": cwd}
            })
            .to_string()];
            let img_count = match i {
                0 => 6,
                1 => 1,
                _ => 0,
            };
            for k in 0..img_count {
                let big = "A".repeat(70_000);
                lines.push(
                    serde_json::json!({
                        "timestamp": "2026-01-01T00:00:01Z", "type": "response_item",
                        "payload": {"type": "function_call_output", "call_id": format!("c{k}"), "output": [{"type": "input_image", "image_url": format!("data:image/png;base64,{big}")}]}
                    })
                    .to_string(),
                );
            }
            if i == 1 {
                // 超 64KB 且含 input_image 字样但不是图片输出的行：不得误计。
                lines.push(
                    serde_json::json!({
                        "type": "response_item",
                        "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": format!("input_image {}", "B".repeat(70_000))}]}
                    })
                    .to_string(),
                );
            }
            std::fs::write(&shard, lines.join("\n") + "\n").unwrap();
            conn.execute(
                "INSERT INTO threads (id, title, project_id, cwd, model_provider, model, reasoning_effort, thread_source, archived, created_at, updated_at, rollout_path, source, attached_thread_parent_id) VALUES (?1, 't', ?2, ?3, 'halcyon', 'hcy-kimi/k3.2-flash', 'low', 'user', 0, 1, 2, ?4, 'vscode', ?5)",
                rusqlite::params![
                    tid,
                    project_id,
                    cwd.to_string_lossy(),
                    format!("sessions/rollout-2026-01-01T00-00-00-{tid}.jsonl"),
                    parent
                ],
            )
            .unwrap();
        }
        drop(conn);
        (dir, tids)
    }

    #[test]
    fn s3_perf_list_and_unified_avoid_scan_file_with_identical_json() {
        let (dir, _) = s3_perf_fixture();
        let home = dir.path();
        let info = crate::rewrite::ModelInfo {
            default_provider: "openai".to_string(),
            default_model: "gpt-5".to_string(),
            available_models: ["gpt-5".to_string(), "hcy-kimi/k3.2-flash".to_string()]
                .into_iter()
                .collect(),
        };
        let filter = TaskFilter {
            include_archived: true,
            include_guardian_review: true,
            ..Default::default()
        };
        let golden_list = serde_json::to_value(list_tasks(home, Some(&info), &filter)).unwrap();
        let sessions = home.join("sessions");
        let golden_uni = serde_json::to_value(crate::unified_scan::scan_all_with_options(
            home, &sessions, &info, true,
        ))
        .unwrap();

        crate::repair::reset_test_io_counters();
        let after_list = serde_json::to_value(list_tasks(home, Some(&info), &filter)).unwrap();
        let after_uni = serde_json::to_value(crate::unified_scan::scan_all_with_options(
            home, &sessions, &info, true,
        ))
        .unwrap();
        assert_eq!(after_list, golden_list, "list_tasks 输出必须逐字不变");
        assert_eq!(after_uni, golden_uni, "unified_scan 输出必须逐字不变");
        let (scan_file_calls, _) = crate::repair::test_io_counters();
        assert_eq!(
            scan_file_calls, 0,
            "盘点与统一扫描不得再调用全内容 scan_file（实测调用 {scan_file_calls} 次）"
        );
    }

    #[test]
    fn s3_perf_history_and_subset_enqueue_avoid_full_inventory_io() {
        use crate::auto_repair::{AutoRepair, RepairKinds, RepairRecord};
        let (dir, tids) = s3_perf_fixture();
        let home = dir.path();
        let rec = |tid: &str| RepairRecord {
            thread_id: tid.to_string(),
            title: Some("old".to_string()),
            project: Some("OldProj".to_string()),
            project_source: Some("assignment".to_string()),
            target_cwd: None,
            kinds: RepairKinds::model_only(),
            outcome: "done".to_string(),
            details: Vec::new(),
            executed_at: "2026-01-01 00:00:00".to_string(),
            elapsed_ms: None,
        };
        let records = vec![rec(&tids[0]), rec(&tids[3])];
        let golden_reproj =
            serde_json::to_value(AutoRepair::reproject_history(home, records.clone())).unwrap();
        crate::repair::reset_test_io_counters();
        let after_reproj =
            serde_json::to_value(AutoRepair::reproject_history(home, records)).unwrap();
        assert_eq!(after_reproj, golden_reproj, "reproject_history 输出不变");
        assert_eq!(
            crate::repair::test_io_counters(),
            (0, 0),
            "reproject_history 不应触发全内容 scan_file 或逐分片图片计数"
        );

        let data_dir = home.join("data");
        // 1) 显式提供商/模型变更只查选中项：报告一致且 scan_shard_metadata 调用少于全分片数。
        let mut ar = AutoRepair::load(&data_dir);
        let golden_p = serde_json::to_value(
            ar.enqueue_provider_change(home, &[tids[1].clone()], "halcyon", "hcy-kimi/new-model")
                .unwrap(),
        )
        .unwrap();
        ar.queue.items.clear();
        crate::repair::reset_test_io_counters();
        let after_p = serde_json::to_value(
            ar.enqueue_provider_change(home, &[tids[1].clone()], "halcyon", "hcy-kimi/new-model")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(after_p, golden_p);
        assert_eq!(crate::repair::test_io_counters(), (0, 0));

        // 2) CWD 子集入队。
        ar.queue.items.clear();
        let target_dir = home.to_string_lossy().to_string();
        let golden_cwd = serde_json::to_value(
            ar.enqueue_cwd_repair(home, &[tids[2].clone()], &target_dir)
                .unwrap(),
        )
        .unwrap();
        ar.queue.items.clear();
        crate::repair::reset_test_io_counters();
        let after_cwd = serde_json::to_value(
            ar.enqueue_cwd_repair(home, &[tids[2].clone()], &target_dir)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(after_cwd, golden_cwd);
        assert_eq!(crate::repair::test_io_counters(), (0, 0));

        // 3) 图片瘦身子集入队（读取 oversized_images）：数量结果一致且不跑 scan_file。
        ar.queue.items.clear();
        let sel_img = vec![tids[0].clone(), tids[1].clone()];
        let golden_img =
            serde_json::to_value(ar.enqueue_image_slim(home, &sel_img).unwrap()).unwrap();
        ar.queue.items.clear();
        reset_test_shard_meta_scans();
        crate::repair::reset_test_io_counters();
        let after_img =
            serde_json::to_value(ar.enqueue_image_slim(home, &sel_img).unwrap()).unwrap();
        assert_eq!(after_img, golden_img);
        assert_eq!(
            crate::repair::test_io_counters().0,
            0,
            "图片入队不应调用 scan_file"
        );
    }

    #[test]
    fn s3_perf_collect_thread_shards_skips_heavy_shard_metadata() {
        let (dir, tids) = s3_perf_fixture();
        let index = index_shard_paths_by_owner(dir.path());
        for tid in &tids {
            assert_eq!(
                index.get(tid).cloned().unwrap_or_default(),
                collect_thread_shard_paths(dir.path(), tid),
                "owner 索引查表结果必须与逐任务 collect_thread_shard_paths 完全一致"
            );
            assert_eq!(index.get(tid).map(|v| v.len()), Some(1));
        }
        reset_test_shard_meta_scans();
        let paths = collect_thread_shard_paths(dir.path(), &tids[0]);
        assert_eq!(paths.len(), 1);
        assert_eq!(
            test_shard_meta_scans(),
            0,
            "collect_thread_shard_paths 不得对每个分片跑 scan_shard_metadata（含 compacted/图片扫描）"
        );
    }
}
