//! 单任务迁移的预检与显式执行。

mod write;
pub use write::{
    create_state_db_snapshot, fast_repair_model, has_pending_migration, migrate,
    migrate_with_snapshot, BatchSnapshot, FastRepairOutcome,
};

use crate::migration_history::{inspect, ReplayReport};
use crate::model_repair::{
    conflicting_provider, open_state_db, RolloutAuthority, GUARDIAN_REVIEW_SOURCE,
};
use crate::rewrite::ModelInfo;
use serde::Serialize;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationPreview {
    pub current_provider: Option<String>,
    pub target_provider: String,
    pub current_model: Option<String>,
    pub target_model: String,
    pub provider_conflict: bool,
    pub cwd_missing: Option<bool>,
    pub stale_roots: usize,
    pub replay: Option<ReplayReport>,
    pub replay_error: Option<String>,
    pub migration_error: Option<String>,
}

#[derive(PartialEq, Eq)]
struct Binding {
    path: PathBuf,
    provider: Option<String>,
    model: Option<String>,
    cwd: Option<PathBuf>,
}

fn binding(root: &Path, id: &str) -> Result<Binding, String> {
    let (db, columns) = open_state_db(root).ok_or("无法只读打开任务索引")?;
    if !columns.contains("rollout_path") {
        return Err("当前索引无法定位活动分片".into());
    }
    let column = |key| if columns.contains(key) { key } else { "NULL" };
    let sql = format!(
        "SELECT rollout_path, {}, {}, {}, {} FROM threads WHERE id = ?1",
        column("model_provider"),
        column("model"),
        column("cwd"),
        column("thread_source"),
    );
    let (mut row, source) = db
        .query_row(&sql, [id], |r| {
            let optional = |idx| -> rusqlite::Result<Option<String>> {
                Ok(r.get::<_, Option<String>>(idx)?
                    .filter(|s| !s.trim().is_empty()))
            };
            Ok((
                Binding {
                    path: PathBuf::from(r.get::<_, String>(0)?),
                    provider: optional(1)?,
                    model: optional(2)?,
                    cwd: optional(3)?.map(PathBuf::from),
                },
                optional(4)?,
            ))
        })
        .map_err(|_| "无法定位任务，请检查任务 ID 和本地索引")?;
    if source.as_deref() == Some(GUARDIAN_REVIEW_SOURCE) {
        return Err("自动审查任务不支持迁移".into());
    }
    row.path = resolve_active_shard_path(root, &row.path)?;
    Ok(row)
}

/// 解析任务索引指向的活动分片路径（兼容 `.jsonl`、`.jsonl.zst` 及同名 `.jsonl.zst` 压缩回退）。
/// 严格校验位于 `sessions` 根内、不含 `..`、非网络路径且以 `rollout-` 开头。
pub(crate) fn resolve_active_shard_path(root: &Path, raw_path: &Path) -> Result<PathBuf, String> {
    let rel = raw_path.strip_prefix("sessions").unwrap_or(raw_path);
    let candidate = root.join(rel);
    if candidate
        .components()
        .any(|c| c == std::path::Component::ParentDir)
        || is_network_path(&candidate)
    {
        return Err("活动分片不在会话目录内".into());
    }
    let resolved = match candidate.canonicalize() {
        Ok(p) => p,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && candidate.extension().is_some_and(|ext| ext == "jsonl") =>
        {
            let mut zst_name = candidate
                .file_name()
                .ok_or("不支持的活动分片路径")?
                .to_os_string();
            zst_name.push(".zst");
            candidate
                .with_file_name(zst_name)
                .canonicalize()
                .map_err(|_| "索引指向的活动分片不存在或不可读")?
        }
        Err(_) => return Err("索引指向的活动分片不存在或不可读".into()),
    };
    if !resolved.starts_with(root)
        || !resolved.is_file()
        || !crate::repair::is_rollout_shard(&resolved)
        || !resolved
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("rollout-"))
    {
        return Err("不支持的活动分片路径".into());
    }
    Ok(resolved)
}

#[cfg(windows)]
fn is_network_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(), Some(Component::Prefix(prefix))
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

#[cfg(not(windows))]
fn is_network_path(_: &Path) -> bool {
    false
}

fn missing(path: &Path) -> Option<bool> {
    if !path.is_absolute() || is_network_path(path) {
        return None;
    }
    match path.metadata() {
        Ok(meta) => Some(!meta.is_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(true),
        Err(_) => None,
    }
}

/// 限制单行内存和总输入量，可识别分片中的权威设置。回放完整性由 inspect 另行检查。
fn read_authority(path: &Path, id: &str) -> Result<RolloutAuthority, String> {
    const MAX_BYTES: u64 = 512 * 1024 * 1024;
    const MAX_LINE: u64 = 16 * 1024 * 1024;
    let file = std::fs::File::open(path).map_err(|_| "无法读取活动分片")?;
    let stream: Box<dyn Read> = if crate::repair::is_compressed_shard(path) {
        let mut decoder = zstd::stream::read::Decoder::new(file).map_err(|_| "无法解压活动分片")?;
        decoder.window_log_max(26).map_err(|_| "无法解压活动分片")?;
        Box::new(decoder)
    } else {
        Box::new(file)
    };
    let mut reader = BufReader::new(stream);
    let mut authority = RolloutAuthority::default();
    let mut remaining = MAX_BYTES;
    let mut line = Vec::new();
    loop {
        line.clear();
        let limit = remaining.min(MAX_LINE);
        let size = (&mut reader)
            .take(limit + 1)
            .read_until(b'\n', &mut line)
            .map_err(|_| "无法读取活动分片")? as u64;
        if size == 0 {
            break;
        }
        if size > limit {
            return Err("活动分片超过预检资源上限".into());
        }
        let first = remaining == MAX_BYTES;
        remaining -= size;
        let record = serde_json::from_slice::<Value>(&line).ok();
        if first
            && !record.as_ref().is_some_and(|r| {
                r["type"] == "session_meta"
                    && r["payload"]
                        .get("id")
                        .or_else(|| r["payload"].get("session_id"))
                        .and_then(Value::as_str)
                        == Some(id)
            })
        {
            return Err("无法确认活动分片归属".into());
        }
        if let Some(record) = &record {
            authority.observe(record, &record["payload"]);
        }
    }
    if remaining == MAX_BYTES {
        return Err("活动分片为空".into());
    }
    Ok(authority)
}

/// 未经索引确认的路径不按文件名或修改时间猜测，避免预检了错误的历史。
pub fn preview(home: &Path, input: &str, info: &ModelInfo) -> Result<MigrationPreview, String> {
    let id = crate::repair::parse_thread_id(input);
    let id = uuid::Uuid::parse_str(&id)
        .map_err(|_| "请输入有效的任务 ID 或深链")?
        .to_string();
    let root = home
        .join("sessions")
        .canonicalize()
        .map_err(|_| "找不到会话目录")?;
    let initial = binding(&root, &id)?;
    let stamp = || {
        let m = initial.path.metadata().map_err(|_| "无法读取分片状态")?;
        Ok::<_, String>((m.len(), m.modified().map_err(|_| "无法读取分片修改时间")?))
    };
    let before = stamp()?;
    let authority = read_authority(&initial.path, &id)?;
    if authority.guardian {
        return Err("自动审查任务不支持迁移".into());
    }
    let target = &info.default_provider;
    let mismatch = conflicting_provider(initial.provider.as_deref(), target)
        .or_else(|| conflicting_provider(authority.provider.as_deref(), target));
    let cwd_missing = match (
        initial.cwd.as_deref().and_then(missing),
        authority.cwd.as_deref().and_then(missing),
    ) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (a, b) => a.or(b),
    };
    let stale_roots = crate::roots_repair::scan_stale_roots(home)
        .into_iter()
        .find(|r| r.thread_id == id)
        .map_or(0, |r| r.stale.len());
    let (replay, replay_error) = match inspect(&root, &id, &initial.path) {
        Ok(report) => (Some(report), None),
        Err(reason) => (None, Some(reason)),
    };
    let migration_error = mismatch.as_deref().and_then(|source| {
        if replay_error.is_some() {
            None
        } else {
            write::validate_plan(home, &id, source, info).err()
        }
    });
    if stamp()? != before || initial != binding(&root, &id)? {
        return Err("任务在预检期间发生改变，请重新检查".into());
    }
    Ok(MigrationPreview {
        provider_conflict: mismatch.is_some(),
        current_provider: mismatch.or(initial.provider).or(authority.provider),
        current_model: authority.model.or(initial.model),
        target_model: info.default_model.clone(),
        target_provider: target.clone(),
        cwd_missing,
        stale_roots,
        replay,
        replay_error,
        migration_error,
    })
}
