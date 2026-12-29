//! 修复历史记录：JSONL 追加/读取/删除/清空与按当前项目归属只读重投影（历史文件不被重投影改写）。

use super::{AutoRepair, RepairKinds};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// 修复历史：每次执行一条记录（JSONL 追加），供「记录」页检索。
pub(super) const HISTORY_FILE: &str = "repair-history.jsonl";

/// 一条修复历史记录：任务 + 原因（kinds）+ 结果 + 明细 + 时间。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairRecord {
    pub thread_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_cwd: Option<String>,
    pub kinds: RepairKinds,
    /// "done" / "failed" / "skipped"
    pub outcome: String,
    /// 逐类明细（改写条数、备份路径、目标模型、错误信息等）。
    #[serde(default)]
    pub details: Vec<String>,
    /// 本地时间（yyyy-MM-dd HH:mm:ss）。
    pub executed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

impl AutoRepair {
    /// 追加一条修复历史（JSONL，一行一条，新记录在前端倒序展示）。
    pub fn append_history(&self, record: &RepairRecord) {
        if let Ok(mut line) = serde_json::to_string(record) {
            line.push('\n');
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.data_dir.join(HISTORY_FILE))
            {
                use std::io::Write;
                let _ = file.write_all(line.as_bytes());
            }
        }
    }

    /// 读取修复历史（最新的在最后；读取失败返回空）。
    pub fn load_history(data_dir: &Path) -> Vec<RepairRecord> {
        std::fs::read_to_string(data_dir.join(HISTORY_FILE))
            .map(|text| {
                text.lines()
                    .filter_map(|line| serde_json::from_str::<RepairRecord>(line).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 删除一条修复历史。`display_index` 是「最新在前」展示顺序里的下标
    ///（前端读到的是 reverse 后的列表，这里同样反转再删，删完写回文件顺序）。
    pub fn delete_history_at(data_dir: &Path, display_index: usize) -> Result<(), String> {
        let mut records = Self::load_history(data_dir);
        records.reverse();
        if display_index >= records.len() {
            return Err(format!("记录下标越界: {display_index}"));
        }
        records.remove(display_index);
        records.reverse();
        Self::write_history(data_dir, &records)
    }

    /// 清空全部修复历史，返回删除的条数。
    pub fn clear_history(data_dir: &Path) -> Result<usize, String> {
        let n = Self::load_history(data_dir).len();
        Self::write_history(data_dir, &[])?;
        Ok(n)
    }

    /// 整文件重写历史（临时文件 + rename，避免半写状态）。
    pub(super) fn write_history(data_dir: &Path, records: &[RepairRecord]) -> Result<(), String> {
        let path = data_dir.join(HISTORY_FILE);
        let mut text = String::new();
        for record in records {
            let line = serde_json::to_string(record).map_err(|e| e.to_string())?;
            text.push_str(&line);
            text.push('\n');
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("写历史临时文件失败: {e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("替换历史文件失败: {e}"))?;
        Ok(())
    }

    /// 按当前有效项目归属重投影历史记录（只改内存返回值，不写回历史文件）。
    pub fn reproject_history(
        codex_home: &Path,
        mut records: Vec<RepairRecord>,
    ) -> Vec<RepairRecord> {
        let ownership: std::collections::HashMap<String, (Option<String>, Option<String>)> =
            crate::task_center::list_tasks_meta(
                codex_home,
                None,
                &crate::task_center::TaskFilter {
                    include_archived: true,
                    include_guardian_review: true,
                    ..Default::default()
                },
            )
            .into_iter()
            .map(|t| (t.thread_id, (t.project, t.project_source)))
            .collect();
        for record in records.iter_mut() {
            if let Some((project, project_source)) = ownership.get(&record.thread_id) {
                record.project = project.clone();
                record.project_source = project_source.clone();
            }
        }
        records
    }
}
