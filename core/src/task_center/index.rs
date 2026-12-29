//! 任务中心盘点索引与构建：分片元信息扫描、状态库读取与只读盘点聚合（纯只读，不做过滤查询或导出）。

use super::tombstone::load_deleted_tombstones;
use super::{ShardFileInfo, TaskSummary, MAX_SCAN_DECODED_BYTES};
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
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

pub(super) struct DbThreadRow {
    pub(super) thread_id: String,
    pub(super) title: Option<String>,
    pub(super) name: Option<String>,
    pub(super) project_id: Option<String>,
    pub(super) cwd: Option<String>,
    pub(super) model_provider: Option<String>,
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    pub(super) thread_source: Option<String>,
    pub(super) archived: bool,
    pub(super) created_at: Option<i64>,
    pub(super) updated_at: Option<i64>,
    pub(super) rollout_path: Option<String>,
    pub(super) parent_id: Option<String>,
}

pub(super) fn parent_from_source_json(raw: Option<String>) -> Option<String> {
    let raw = raw?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.pointer("/subagent/thread_spawn/parent_thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(super) fn extract_shard_parent_id(payload: &Value) -> Option<String> {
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
pub(super) struct HistoryBaseRef {
    pub(super) parent_ref: String,
    pub(super) end_byte_offset: u64,
    pub(super) end_ordinal_exclusive: Option<u64>,
}

#[derive(Clone)]
pub(super) struct ScannedShard {
    pub(super) path: PathBuf,
    pub(super) name: String,
    pub(super) format: String,
    pub(super) bytes: u64,
    pub(super) modified: Option<std::time::SystemTime>,
    pub(super) in_archived_dir: bool,
    pub(super) ref_id: Option<String>,
    pub(super) owner_id: Option<String>,
    pub(super) guardian: bool,
    pub(super) cwd: Option<String>,
    /// 本分片中最新一条 `compacted` 检查点是否含复杂字段；`None` 表示该分片无 `compacted`。
    pub(super) latest_checkpoint_complex: Option<bool>,
    pub(super) oversized_images: usize,
    pub(super) history_base_ref: Option<HistoryBaseRef>,
    pub(super) parent_id: Option<String>,
    pub(super) authority_provider: Option<String>,
    pub(super) authority_model: Option<String>,
    pub(super) turn_context_model: Option<String>,
}

pub(super) fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

pub(super) fn read_optional_ts(row: &rusqlite::Row<'_>, idx: usize) -> Option<i64> {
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

pub(super) fn load_db_threads(
    sessions_root: &Path,
) -> (Vec<DbThreadRow>, bool, HashMap<String, String>) {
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

pub(super) fn scan_shard_metadata(path: &Path, in_archived_dir: bool) -> Option<ScannedShard> {
    scan_shard_metadata_inner(path, in_archived_dir, true)
}

// 三个标记互为非重叠字面量（无前缀/后缀交叉），一次正则预筛选即可给出与三次独立子串扫描完全一致的结果。
static SHARD_MARKER_RE: std::sync::LazyLock<regex::bytes::Regex> = std::sync::LazyLock::new(|| {
    regex::bytes::Regex::new("compacted|thread_settings_applied|turn_context")
        .expect("static shard marker regex")
});

pub(super) fn shard_line_markers(line: &[u8]) -> (bool, bool, bool) {
    let (mut has_compacted, mut has_settings, mut has_turn_ctx) = (false, false, false);
    for m in SHARD_MARKER_RE.find_iter(line) {
        match m.as_bytes() {
            b"compacted" => has_compacted = true,
            b"thread_settings_applied" => has_settings = true,
            b"turn_context" => has_turn_ctx = true,
            _ => {}
        }
        if has_compacted && has_settings && has_turn_ctx {
            break;
        }
    }
    (has_compacted, has_settings, has_turn_ctx)
}

pub(super) fn scan_shard_metadata_inner(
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
        let (has_compacted, has_settings, has_turn_ctx) = shard_line_markers(&line);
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
        modified: meta.modified().ok(),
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

pub(super) fn collect_all_shards(codex_home: &Path, include_images: bool) -> Vec<ScannedShard> {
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

pub(super) fn classify_source(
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

pub(super) fn cwd_exists_opt(cwd: Option<&str>) -> Option<bool> {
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

pub(super) fn path_matches(candidate: &Path, shard_path: &Path) -> bool {
    if candidate == shard_path {
        return true;
    }
    if let (Ok(a), Ok(b)) = (candidate.canonicalize(), shard_path.canonicalize()) {
        return a == b;
    }
    false
}

pub(super) struct BuiltTask {
    pub(super) summary: TaskSummary,
    pub(super) shard_files: Vec<ShardFileInfo>,
    pub(super) active_shard_path: Option<PathBuf>,
    pub(super) stale_roots: Vec<String>,
    pub(super) lineage_breaks: Vec<String>,
}

pub(super) fn build_inventory(
    codex_home: &Path,
    info: Option<&ModelInfo>,
    data_dir: Option<&Path>,
) -> Vec<BuiltTask> {
    build_inventory_with_images(codex_home, info, data_dir, true)
}

pub(super) fn build_inventory_with_images(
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
pub(super) fn scan_ancestor_checkpoint_complex(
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
pub(super) fn resolve_latest_checkpoint_complex(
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
pub(super) fn resolve_parent_projects(out: &mut [BuiltTask]) {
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
pub(super) fn build_one_task(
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
    let preferred = crate::model_repair::preferred_rollout_path(
        rollout_path.as_deref().map(Path::new),
        sessions_root,
    );
    let active_shard = preferred
        .as_deref()
        .and_then(|p| {
            owned_shards
                .iter()
                .find(|s| path_matches(p, &s.path))
                .copied()
        })
        .or_else(|| {
            owned_shards
                .iter()
                .max_by(|a, b| (a.modified, &a.path).cmp(&(b.modified, &b.path)))
                .copied()
        });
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
