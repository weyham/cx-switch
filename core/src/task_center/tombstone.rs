//! CXS 成功删除任务标记：持久化格式、容错读取与官方删除成功后的标记写入。

use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// CXS 管理目录内的成功删除标记文件（只存排序去重后的 UUID 字符串数组）。
pub(super) const TOMBSTONE_FILE: &str = "deleted-task-tombstones.json";

pub(super) fn tombstone_file(data_dir: &Path) -> PathBuf {
    data_dir.join(TOMBSTONE_FILE)
}

pub(super) fn normalize_tombstone_id(raw: &str) -> Option<String> {
    let parsed = crate::repair::parse_thread_id(raw);
    uuid::Uuid::parse_str(&parsed).ok().map(|u| u.to_string())
}

/// 读取删除标记（文件缺失、JSON 非法或类型不符时静默回退为空集合，不阻断只读盘点）。
pub(super) fn load_deleted_tombstones(data_dir: &Path) -> HashSet<String> {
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
