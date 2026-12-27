//! 任务修复队列与离线执行（模块 `auto_repair`）。
//!
//! 流程：
//! 用户在修复页手动扫描并勾选入队 →
//! Codex 完全退出后经快路径或 app-server `thread/resume` 官方路径串行执行。
//! 队列持久化，Halcyon 重启不丢；执行前用户可在面板取消；
//! 不再监听 `config.toml` 切换自动扫描入队。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::appserver::AppServerClient;
use crate::rewrite::ModelInfo;
use crate::roots_repair::repair_stale_roots;
use crate::unified_scan::UnifiedTask;

/// 有项目归属的 thread id 集合（仅 `.codex-global-state.sqlite`）。
pub fn project_thread_ids(codex_home: &Path) -> HashSet<String> {
    crate::global_state::load_project_thread_ids(codex_home)
}

const QUEUE_FILE: &str = "auto-repair-queue.json";
/// 修复历史：每次执行一条记录（JSONL 追加），供「记录」页检索。
const HISTORY_FILE: &str = "repair-history.jsonl";

/// 一条修复历史记录：任务 + 原因（kinds）+ 结果 + 明细 + 时间。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairRecord {
    pub thread_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum QueueStatus {
    Pending,
    Done,
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueItem {
    pub thread_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    pub status: QueueStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration_from: Option<String>,
    /// 独立「更改提供商」入队时的显式目标提供商（优先于队列全局 target_provider）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_provider: Option<String>,
    /// 独立「更改提供商」入队时的显式目标模型（优先于队列全局 target_model）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_model: Option<String>,
    #[serde(default)]
    pub automatic: bool,
    #[serde(default)]
    pub retry_after_ms: u64,
    /// 该项要执行的修复类型；旧队列文件无此字段时按「仅模型」兼容。
    #[serde(default = "RepairKinds::model_only")]
    pub kinds: RepairKinds,
}

impl QueueItem {
    /// 单一事实源：仅当 `target_provider` 与 `target_model` 均非空时视为显式目标项。
    pub fn explicit_target(&self) -> Option<(&str, &str)> {
        let tp = self
            .target_provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let tm = self
            .target_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        Some((tp, tm))
    }
}

/// 独立「更改提供商」入队跳过项说明。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderChangeSkip {
    pub thread_id: String,
    pub title: Option<String>,
    pub reason: String,
}

/// 独立「更改提供商」入队结果汇总。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderChangeReport {
    pub enqueued: usize,
    pub skipped: Vec<ProviderChangeSkip>,
}

/// 一次修复要执行的类型集合（「一次修复执行所有适用类型」）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RepairKinds {
    pub model: bool,
    #[serde(default)]
    pub migration: bool,
    pub roots: bool,
    /// 血缘断链回填（旧队列文件无此字段时按 false 兼容）。
    #[serde(default)]
    pub lineage: bool,
    /// 超大图片条目离线瘦身（旧队列文件无此字段时按 false 兼容）。
    #[serde(default)]
    pub images: bool,
}

impl RepairKinds {
    pub fn model_only() -> Self {
        Self {
            model: true,
            migration: false,
            roots: false,
            lineage: false,
            images: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.model && !self.migration && !self.roots && !self.lineage && !self.images
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoRepairQueue {
    /// 本队列的目标模型（触发时的默认模型）。
    #[serde(default)]
    pub target_model: String,
    /// 旧队列没有提供商信息，启动时重新评估模型项。
    #[serde(default)]
    pub target_provider: String,
    /// 写入者冲突后的最早重试时间（epoch 毫秒）；0 表示可立即执行。
    #[serde(default)]
    pub retry_after_ms: u64,
    #[serde(default)]
    pub items: Vec<QueueItem>,
}

impl AutoRepairQueue {
    fn matches_target(&self, info: &ModelInfo) -> bool {
        self.target_model == info.default_model && self.target_provider == info.default_provider
    }

    fn set_target(&mut self, info: &ModelInfo) {
        if !self.matches_target(info) {
            self.retry_after_ms = 0;
        }
        self.target_model.clone_from(&info.default_model);
        self.target_provider.clone_from(&info.default_provider);
    }

    pub fn pending_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.status == QueueStatus::Pending)
            .count()
    }

    pub fn ready_count(&self, now: u64) -> usize {
        self.items
            .iter()
            .filter(|i| i.status == QueueStatus::Pending && i.retry_after_ms <= now)
            .count()
    }
}

#[derive(Clone)]
pub struct AutoRepair {
    data_dir: PathBuf,
    pub queue: AutoRepairQueue,
}

#[derive(Default, Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct RepairCounts {
    pub done: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl RepairCounts {
    pub fn settled(self) -> usize {
        self.done + self.failed + self.skipped
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RepairOutcome {
    Done,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BatchRepairEntry {
    pub thread_id: String,
    pub title: Option<String>,
    pub project: Option<String>,
    pub outcome: RepairOutcome,
    pub details: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BatchRepairSummary {
    pub done: usize,
    pub failed: usize,
    pub skipped: usize,
    pub remaining: usize,
    pub elapsed_ms: u64,
    pub paused: bool,
    pub items: Vec<BatchRepairEntry>,
}

impl BatchRepairSummary {
    pub fn counts(&self) -> RepairCounts {
        RepairCounts {
            done: self.done,
            failed: self.failed,
            skipped: self.skipped,
        }
    }
}

fn is_external_codex_running(
    active_child_pid: &std::sync::atomic::AtomicU32,
    running: &impl Fn(&[u32]) -> bool,
) -> bool {
    let pid = active_child_pid.load(std::sync::atomic::Ordering::Acquire);
    if pid == 0 {
        running(&[])
    } else {
        running(&[pid])
    }
}

fn reset_projection_after_mutation(
    codex_home: &Path,
    thread_id: &str,
    roots: &[PathBuf],
    details: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    // 瘦身或血缘回填改变分片字节长度后，分页历史投影游标可能越过 EOF，
    // 仅在确实发生改动时重置投影并创建一致性备份。
    match crate::repair::reset_thread_projection(codex_home, thread_id, roots) {
        Ok((summary, n)) => {
            details.push(format!("投影重置：{summary}（清除 {n} 行）"));
        }
        Err(e) => errors.push(format!("投影重置失败: {e}")),
    }
}

fn run_image_slim_pipeline(
    codex_home: &Path,
    thread_id: &str,
    run_lineage_check: bool,
    details: &mut Vec<String>,
    errors: &mut Vec<String>,
    reason_suffix: &str,
) {
    let roots = crate::codex_paths::all_sessions_dirs(codex_home);
    let keep_recent = crate::config::DEFAULT_IMAGE_SLIM_KEEP_RECENT;
    let mut mutated = false;
    match crate::repair::slim_thread_images(thread_id, &roots, keep_recent) {
        Ok(report) if report.slimmed == 0 => {
            details.push(format!("图片瘦身：扫描已无需瘦身{reason_suffix}"));
        }
        Ok(report) => {
            mutated = true;
            let saved_mb =
                report.bytes_before.saturating_sub(report.bytes_after) as f64 / 1024.0 / 1024.0;
            details.push(format!(
                "图片瘦身：替换 {} 张（保留最近 {keep_recent} 张），回放体积缩小 {saved_mb:.1} MB{reason_suffix}",
                report.slimmed
            ));
            details.extend(
                report
                    .backups
                    .iter()
                    .map(|b| format!("备份 {}", b.display())),
            );
            // 直接消费瘦身阶段产出的血缘回填与错误，避免重复跑一遍血缘修复。
            if !report.lineage_backfills.is_empty() {
                details.push(format!(
                    "血缘断链：回填 {} 处（图片瘦身联动）",
                    report.lineage_backfills.len()
                ));
                details.extend(report.lineage_backfills);
            }
            errors.extend(report.lineage_errors);
        }
        Err(e) => errors.push(format!("图片瘦身失败: {e}")),
    }
    if run_lineage_check && errors.is_empty() {
        let (fixes, lineage_errors) = crate::repair::repair_lineage_breaks(thread_id, &roots);
        if !fixes.is_empty() {
            mutated = true;
            details.push(format!("血缘断链：回填 {} 处", fixes.len()));
            details.extend(fixes);
        }
        let (fatal, warnings): (Vec<_>, Vec<_>) = lineage_errors
            .into_iter()
            .partition(crate::repair::LineageIssue::is_fatal);
        for w in &warnings {
            details.push(format!("血缘警告（跳过）：{w}"));
        }
        errors.extend(fatal.into_iter().map(|i| i.message));
    }
    if mutated {
        reset_projection_after_mutation(codex_home, thread_id, &roots, details, errors);
    }
}

fn sanitize_batch_detail(line: &str) -> String {
    let cleaned = if let Some(rest) = line.strip_prefix("备份 ") {
        if rest.contains('/') || rest.contains('\\') {
            let name = Path::new(rest)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .filter(|n| !n.is_empty());
            match name {
                Some(file) => format!("备份 {file}"),
                None => "备份已创建".to_string(),
            }
        } else {
            line.to_string()
        }
    } else {
        line.to_string()
    };
    crate::server::redact_secret_like_tokens(&cleaned)
}

impl RepairOutcome {
    fn record(self, counts: &mut RepairCounts) -> &'static str {
        match self {
            Self::Done => {
                counts.done += 1;
                "done"
            }
            Self::Failed => {
                counts.failed += 1;
                "failed"
            }
            Self::Skipped => {
                counts.skipped += 1;
                "skipped"
            }
        }
    }
}

fn resume_skip_reason(message: &str) -> Option<&'static str> {
    let error = message.to_ascii_lowercase();
    if error.contains("cannot change this thread's model provider")
        || (error.contains("this chat uses") && error.contains("current provider is"))
    {
        Some("提供商不一致，需要单独迁移。未切换模型")
    } else if error.contains("unloaded multi-agent v2 sub-agent") {
        Some("子任务无法单独恢复")
    } else if error.contains("no rollout found")
        || (error.contains("failed to resolve rollout path")
            && error.contains("file does not exist"))
    {
        Some("找不到任务历史文件")
    } else {
        None
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ModelRepairStep {
    Done(Vec<String>),
    Skipped(String),
    RetryLater,
    Abort,
    Failed(String),
}

fn dispatch_same_provider_model_repair(
    target_model: &str,
    mut try_app_server: impl FnMut() -> Result<Result<(), String>, String>,
    mut try_fast_fallback: impl FnMut() -> Result<crate::migration::FastRepairOutcome, String>,
    still_allowed: impl Fn() -> bool,
    has_pending_migration: impl Fn() -> bool,
) -> ModelRepairStep {
    match try_app_server() {
        Ok(Ok(())) => ModelRepairStep::Done(vec![format!(
            "模型：已切换为 {target_model}（路径：app-server）"
        )]),
        Ok(Err(e)) if e.contains("already has an active writer") => ModelRepairStep::RetryLater,
        Ok(Err(e)) => {
            if let Some(skip_reason) = resume_skip_reason(&e) {
                ModelRepairStep::Skipped(format!("模型：{skip_reason}"))
            } else {
                ModelRepairStep::Failed(format!("模型修复失败: {e}"))
            }
        }
        Err(spawn_err) => {
            log::warn!("app-server 不可用，同提供商模型修复回退本地快路径：{spawn_err}");
            match try_fast_fallback() {
                Ok(crate::migration::FastRepairOutcome::Done(mut msgs)) => {
                    let mut out = vec![format!(
                        "模型：app-server 不可用，已回退本地快路径（原因：{spawn_err}）"
                    )];
                    out.append(&mut msgs);
                    ModelRepairStep::Done(out)
                }
                Ok(crate::migration::FastRepairOutcome::Skipped(reason)) => {
                    ModelRepairStep::Skipped(format!(
                        "模型：{reason}（app-server 不可用，已回退本地快路径：{spawn_err}）"
                    ))
                }
                Ok(crate::migration::FastRepairOutcome::Fallback(fast_reason)) => {
                    ModelRepairStep::Failed(format!(
                        "模型修复失败：app-server 不可用（{spawn_err}），快路径回退（{fast_reason}）"
                    ))
                }
                Err(_) if !still_allowed() && !has_pending_migration() => ModelRepairStep::Abort,
                Err(e) => ModelRepairStep::Failed(format!(
                    "模型快路径修复失败: {e}（app-server 不可用原因：{spawn_err}）"
                )),
            }
        }
    }
}

fn resolve_effective_model_target(
    item: &QueueItem,
    queue: &AutoRepairQueue,
) -> (String, String, bool) {
    if let Some((tp, tm)) = item.explicit_target() {
        (tp.to_string(), tm.to_string(), true)
    } else {
        (
            queue.target_provider.clone(),
            queue.target_model.clone(),
            false,
        )
    }
}

impl AutoRepair {
    pub fn load(data_dir: &Path) -> Self {
        let mut queue = std::fs::read_to_string(data_dir.join(QUEUE_FILE))
            .ok()
            .and_then(|text| serde_json::from_str::<AutoRepairQueue>(&text).ok())
            .unwrap_or_default();
        // 队列不变量：队列只放显式手动入队的待执行项。
        // 执行结果（成功/失败）一律写修复历史，不在队列沉淀；
        // 旧版切换自动入队项（automatic = true）与非 Pending 条目在加载时丢弃并立即落盘。
        let before = queue.items.len();
        queue
            .items
            .retain(|i| i.status == QueueStatus::Pending && !i.automatic);
        let dropped = queue.items.len() != before;
        let ar = Self {
            data_dir: data_dir.to_path_buf(),
            queue,
        };
        if dropped {
            ar.save();
        }
        ar
    }

    pub fn save(&self) {
        let path = self.data_dir.join(QUEUE_FILE);
        if let Ok(text) = serde_json::to_string_pretty(&self.queue) {
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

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
    fn write_history(data_dir: &Path, records: &[RepairRecord]) -> Result<(), String> {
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

    fn has_pending_model_or_migration(&self) -> bool {
        self.queue.items.iter().any(|item| {
            item.status == QueueStatus::Pending
                && item.explicit_target().is_none()
                && (item.kinds.model || item.kinds.migration)
        })
    }

    fn clear_pending_model_and_migration(&mut self) -> usize {
        self.queue.retry_after_ms = 0;
        let mut cleared = 0;
        self.queue.items.retain_mut(|item| {
            if item.status == QueueStatus::Pending && item.explicit_target().is_none() {
                let touched =
                    item.kinds.model || item.kinds.migration || item.migration_from.is_some();
                item.kinds.model = false;
                item.kinds.migration = false;
                item.migration_from = None;
                item.retry_after_ms = 0;
                if touched {
                    cleared += 1;
                }
                !item.kinds.is_empty()
            } else {
                true
            }
        });
        cleared
    }

    /// 独立「更改提供商」入队：支持将任务切换到 Codex 已登记的任意目标提供商
    /// （目标可不同于 `config.toml` 当前全局活跃提供商），也支持在同一提供商下切换模型；
    /// 逐项持久化目标并保留全部安全护栏。
    pub fn enqueue_provider_change(
        &mut self,
        codex_home: &Path,
        thread_ids: &[String],
        target_provider: &str,
        target_model: &str,
    ) -> Result<ProviderChangeReport, String> {
        let tp = target_provider.trim();
        let tm = target_model.trim();
        if tp.is_empty() || tm.is_empty() {
            return Err("目标提供商与目标模型不能为空".to_string());
        }
        let (_, _, registered) = crate::migration::list_registered_providers(codex_home);
        if !registered.iter().any(|p| p.id == tp) {
            return Err(format!("目标提供商未在 Codex 配置中登记：{tp}"));
        }
        if !crate::config::is_provider_model_compatible(tp, tm) {
            return Err(format!("目标模型 {tm} 与目标提供商 {tp} 不兼容"));
        }

        let explicit_info = ModelInfo {
            default_provider: tp.to_string(),
            default_model: tm.to_string(),
            available_models: [tm.to_string()].into_iter().collect(),
        };
        let inventory = crate::task_center::list_tasks(
            codex_home,
            None,
            &crate::task_center::TaskFilter {
                include_archived: true,
                include_guardian_review: true,
                ..Default::default()
            },
        );
        let by_id: std::collections::HashMap<&str, &crate::task_center::TaskSummary> = inventory
            .iter()
            .map(|t| (t.thread_id.as_str(), t))
            .collect();

        let mut seen = std::collections::HashSet::new();
        let mut enqueued = 0usize;
        let mut skipped = Vec::new();
        for raw_id in thread_ids {
            let tid = raw_id.trim();
            if tid.is_empty() || !seen.insert(tid.to_string()) {
                continue;
            }
            if self.queue.items.iter().any(|item| {
                item.thread_id == tid
                    && item.status == QueueStatus::Pending
                    && (item.kinds.migration || item.kinds.model)
                    && item.explicit_target() == Some((tp, tm))
            }) {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: by_id.get(tid).and_then(|t| t.title.clone()),
                    reason: "已在待执行队列中".to_string(),
                });
                continue;
            }
            let Some(task) = by_id.get(tid) else {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: None,
                    reason: "未找到该任务".to_string(),
                });
                continue;
            };
            if task.archived {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "已归档任务不可更改提供商，请先取消归档".to_string(),
                });
                continue;
            }
            if task.source == "guardian_review" {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "自动审查任务不支持更改提供商".to_string(),
                });
                continue;
            }
            let Some(src) = task
                .model_provider
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            else {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "无法识别任务当前提供商".to_string(),
                });
                continue;
            };
            if src == tp {
                if task.model.as_deref() == Some(tm) {
                    skipped.push(ProviderChangeSkip {
                        thread_id: tid.to_string(),
                        title: task.title.clone(),
                        reason: "已是目标提供商和模型，无需更改".to_string(),
                    });
                    continue;
                }
                // 同提供商切换模型走官方 app-server thread/resume，不受复杂检查点限制。
                // 移除同 thread_id 的全部旧 Pending 项（含残留全局项），保证不共存。
                self.queue
                    .items
                    .retain(|item| !(item.thread_id == tid && item.status == QueueStatus::Pending));
                self.queue.items.push(QueueItem {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    project: task.project.clone(),
                    status: QueueStatus::Pending,
                    migration_from: None,
                    target_provider: Some(tp.to_string()),
                    target_model: Some(tm.to_string()),
                    automatic: false,
                    retry_after_ms: 0,
                    kinds: RepairKinds {
                        model: true,
                        migration: false,
                        roots: false,
                        lineage: false,
                        images: false,
                    },
                });
                enqueued += 1;
                continue;
            }
            if task.has_complex_checkpoint {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "包含复杂检查点，暂不支持更改提供商".to_string(),
                });
                continue;
            }
            if let Err(reason) =
                crate::migration::validate_plan_for_target(codex_home, tid, src, &explicit_info)
            {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason,
                });
                continue;
            }
            // 同任务若已有 Pending 项（含残留全局项或显式项），替换为最新的目标变更。
            self.queue
                .items
                .retain(|item| !(item.thread_id == tid && item.status == QueueStatus::Pending));
            self.queue.items.push(QueueItem {
                thread_id: tid.to_string(),
                title: task.title.clone(),
                project: task.project.clone(),
                status: QueueStatus::Pending,
                migration_from: Some(src.to_string()),
                target_provider: Some(tp.to_string()),
                target_model: Some(tm.to_string()),
                automatic: false,
                retry_after_ms: 0,
                kinds: RepairKinds {
                    model: false,
                    migration: true,
                    roots: false,
                    lineage: false,
                    images: false,
                },
            });
            enqueued += 1;
        }
        self.save();
        Ok(ProviderChangeReport { enqueued, skipped })
    }

    /// 独立专项「图片瘦身」入队：仅对未归档、非自动审查、明文 `.jsonl` 存在超限历史图片
    /// 且不与待执行迁移/显式目标变更冲突的任务置位 `kinds.images = true`。
    pub fn enqueue_image_slim(
        &mut self,
        codex_home: &Path,
        thread_ids: &[String],
    ) -> Result<ProviderChangeReport, String> {
        if crate::migration::has_pending_migration(codex_home) {
            return Err("发现未完成的迁移，请先核对相邻备份并恢复".to_string());
        }
        let inventory = crate::task_center::list_tasks(
            codex_home,
            None,
            &crate::task_center::TaskFilter {
                include_archived: true,
                include_guardian_review: true,
                ..Default::default()
            },
        );
        let by_id: std::collections::HashMap<&str, &crate::task_center::TaskSummary> = inventory
            .iter()
            .map(|t| (t.thread_id.as_str(), t))
            .collect();

        let mut seen = std::collections::HashSet::new();
        let mut enqueued = 0usize;
        let mut skipped = Vec::new();
        for raw_id in thread_ids {
            let tid = raw_id.trim();
            if tid.is_empty() || !seen.insert(tid.to_string()) {
                continue;
            }
            if self.queue.items.iter().any(|item| {
                item.thread_id == tid && item.status == QueueStatus::Pending && item.kinds.images
            }) {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: by_id.get(tid).and_then(|t| t.title.clone()),
                    reason: "已在待执行队列中".to_string(),
                });
                continue;
            }
            if self.queue.items.iter().any(|item| {
                item.thread_id == tid
                    && item.status == QueueStatus::Pending
                    && (item.explicit_target().is_some() || item.kinds.migration)
            }) {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: by_id.get(tid).and_then(|t| t.title.clone()),
                    reason: "该任务已有待执行的提供商/模型变更，请先等待完成或取消".to_string(),
                });
                continue;
            }
            let Some(task) = by_id.get(tid) else {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: None,
                    reason: "未找到该任务".to_string(),
                });
                continue;
            };
            if task.archived {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "已归档任务不可瘦身，请先取消归档".to_string(),
                });
                continue;
            }
            if task.source == "guardian_review" {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "自动审查任务不支持图片瘦身".to_string(),
                });
                continue;
            }
            if task.oversized_images == 0 {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: format!(
                        "无可瘦身的超大明文图片（保留最近 {} 张后无需处理，压缩分片暂不支持原地瘦身）",
                        crate::config::DEFAULT_IMAGE_SLIM_KEEP_RECENT
                    ),
                });
                continue;
            }
            if let Some(existing) = self.queue.items.iter_mut().find(|item| {
                item.thread_id == tid
                    && item.explicit_target().is_none()
                    && !item.kinds.migration
                    && matches!(item.status, QueueStatus::Pending | QueueStatus::Failed(_))
            }) {
                existing.kinds.images = true;
                existing.status = QueueStatus::Pending;
            } else {
                self.queue.items.push(QueueItem {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    project: task.project.clone(),
                    status: QueueStatus::Pending,
                    migration_from: None,
                    target_provider: None,
                    target_model: None,
                    automatic: false,
                    retry_after_ms: 0,
                    kinds: RepairKinds {
                        model: false,
                        migration: false,
                        roots: false,
                        lineage: false,
                        images: true,
                    },
                });
            }
            enqueued += 1;
        }
        if enqueued > 0 {
            self.save();
        }
        Ok(ProviderChangeReport { enqueued, skipped })
    }

    /// 修复页「修复所选」：仅处理独立修复项（同提供商模型不匹配、目录失效、血缘断链）。
    /// 跨提供商迁移与显式模型切换统一走 `enqueue_provider_change`；
    /// 离线历史图片瘦身统一走 `enqueue_image_slim`（显式专项优化）。
    /// 遇到 `provider_mismatch.is_some()` 时仅跳过模型修复，保留其余独立修复项。
    pub fn enqueue_unified(&mut self, info: &ModelInfo, tasks: &[UnifiedTask]) -> usize {
        let target_compatible = crate::config::is_provider_model_compatible(
            &info.default_provider,
            &info.default_model,
        );
        if !self.queue.matches_target(info) || !target_compatible {
            self.queue.set_target(info);
            self.clear_pending_model_and_migration();
        }
        if !target_compatible {
            warn_provider_model_mismatch(&info.default_provider, &info.default_model);
        }
        let mut touched = 0;
        for task in tasks {
            if task.archived {
                continue;
            }
            if task.provider_mismatch.is_some() {
                self.queue.items.retain_mut(|item| {
                    if item.thread_id == task.thread_id && item.explicit_target().is_none() {
                        item.kinds.model = false;
                    }
                    !item.kinds.is_empty()
                });
            }
            // 同 thread_id 已存在显式目标 Pending 项时，不覆盖、不合并也不共存。
            if self.queue.items.iter().any(|i| {
                i.thread_id == task.thread_id
                    && i.status == QueueStatus::Pending
                    && i.explicit_target().is_some()
            }) {
                continue;
            }
            // 内容形态问题只走请求出口实时改写；离线图片瘦身已拆为显式专项优化。
            let kinds = RepairKinds {
                migration: false,
                model: target_compatible
                    && task.model_mismatch.is_some()
                    && task.provider_mismatch.is_none(),
                roots: !task.stale_roots.is_empty(),
                lineage: !task.lineage_breaks.is_empty(),
                images: false,
            };
            if kinds.is_empty() {
                continue;
            }
            if let Some(existing) = self.queue.items.iter_mut().find(|i| {
                i.thread_id == task.thread_id
                    && i.explicit_target().is_none()
                    && matches!(i.status, QueueStatus::Pending | QueueStatus::Failed(_))
            }) {
                if existing.kinds.migration {
                    continue;
                }
                existing.kinds.model |= kinds.model;
                existing.kinds.roots |= kinds.roots;
                existing.kinds.lineage |= kinds.lineage;
                existing.kinds.images |= kinds.images;
                existing.status = QueueStatus::Pending;
            } else {
                self.queue.items.push(QueueItem {
                    thread_id: task.thread_id.clone(),
                    title: task.title.clone(),
                    project: task.project.clone(),
                    status: QueueStatus::Pending,
                    migration_from: None,
                    target_provider: None,
                    target_model: None,
                    automatic: false,
                    retry_after_ms: 0,
                    kinds,
                });
            }
            touched += 1;
        }
        touched
    }

    /// 取消一个待执行项 = 直接从队列移除（「跳过本轮」语义）。
    /// 不再保留 Cancelled 状态：队列只含待执行项，结果看修复历史。
    pub fn cancel(&mut self, thread_id: &str) -> bool {
        let before = self.queue.items.len();
        self.queue
            .items
            .retain(|i| !(i.thread_id == thread_id && i.status == QueueStatus::Pending));
        self.queue.items.len() != before
    }

    /// 落盘前维持队列不变量：只留待执行项，已结算的（Done/Failed）移除。
    /// 结果在结算时已逐条写入修复历史（append_history），移除不丢信息。
    fn prune_and_save(&mut self) {
        self.queue
            .items
            .retain(|i| i.status == QueueStatus::Pending);
        self.save();
    }

    /// 仅在桌面已退出时逐项执行。等待重试的项不写入已结算记录。
    pub fn execute_pending(
        &mut self,
        codex_exe: Option<&Path>,
        work_cwd: &Path,
        codex_home: &Path,
        on_progress: &mut dyn FnMut(usize, usize, &str, RepairOutcome, u64),
    ) -> RepairCounts {
        self.execute_pending_summary(codex_exe, work_cwd, codex_home, on_progress)
            .counts()
    }

    pub fn execute_pending_summary(
        &mut self,
        codex_exe: Option<&Path>,
        work_cwd: &Path,
        codex_home: &Path,
        on_progress: &mut dyn FnMut(usize, usize, &str, RepairOutcome, u64),
    ) -> BatchRepairSummary {
        self.execute_with_probe_summary(
            codex_exe,
            work_cwd,
            codex_home,
            on_progress,
            is_codex_running,
        )
    }

    #[cfg(test)]
    pub(crate) fn execute_with_probe(
        &mut self,
        codex_exe: Option<&Path>,
        work_cwd: &Path,
        codex_home: &Path,
        on_progress: &mut dyn FnMut(usize, usize, &str, RepairOutcome, u64),
        running: impl Fn(&[u32]) -> bool,
    ) -> RepairCounts {
        self.execute_with_probe_summary(codex_exe, work_cwd, codex_home, on_progress, running)
            .counts()
    }

    pub(crate) fn execute_with_probe_summary(
        &mut self,
        codex_exe: Option<&Path>,
        work_cwd: &Path,
        codex_home: &Path,
        on_progress: &mut dyn FnMut(usize, usize, &str, RepairOutcome, u64),
        running: impl Fn(&[u32]) -> bool,
    ) -> BatchRepairSummary {
        let batch_started = std::time::Instant::now();
        let batch_time = now_ms();
        let mut counts = RepairCounts::default();
        let mut items: Vec<BatchRepairEntry> = Vec::new();
        let make_summary = |queue: &AutoRepairQueue,
                            counts: RepairCounts,
                            items: Vec<BatchRepairEntry>,
                            paused: bool| {
            let remaining = queue.pending_count();
            BatchRepairSummary {
                done: counts.done,
                failed: counts.failed,
                skipped: counts.skipped,
                remaining,
                elapsed_ms: batch_started.elapsed().as_millis() as u64,
                paused: paused || remaining > 0,
                items,
            }
        };
        if self.has_pending_model_or_migration()
            && !crate::config::is_provider_model_compatible(
                &self.queue.target_provider,
                &self.queue.target_model,
            )
        {
            let provider = self.queue.target_provider.clone();
            let model = self.queue.target_model.clone();
            self.clear_pending_model_and_migration();
            warn_provider_model_mismatch(&provider, &model);
            self.prune_and_save();
        }
        let total = self.queue.ready_count(batch_time);
        if total == 0
            || self.queue.retry_after_ms > batch_time
            || crate::migration::has_pending_migration(codex_home)
        {
            let paused = self.queue.pending_count() > 0
                || crate::migration::has_pending_migration(codex_home);
            return make_summary(&self.queue, counts, items, paused);
        }
        let sessions = crate::codex_paths::sessions_dir(codex_home);
        let display = crate::model_repair::load_display_index(&sessions);
        let mut client: Option<AppServerClient> = None;
        let active_child_pid = std::sync::atomic::AtomicU32::new(0);
        let mut spawn_error = None;
        let mut batch_snapshot: Option<crate::migration::BatchSnapshot> = None;
        let mut snapshot_attempted = false;
        self.queue.items.sort_by_key(|i| !i.kinds.migration);
        for i in 0..self.queue.items.len() {
            if self.queue.items[i].status != QueueStatus::Pending
                || self.queue.items[i].retry_after_ms > batch_time
            {
                continue;
            }
            let started_item = std::time::Instant::now();
            // 修复中途用户打开了 Codex：中止剩余项，保持 Pending 留待下次。
            // 通过 AtomicU32 动态排除本函数拉起的 app-server 子进程 PID，
            // 让迁移/快路径/快照等全部 guard 实时一致。
            if crate::migration::has_pending_migration(codex_home)
                || is_external_codex_running(&active_child_pid, &running)
            {
                self.prune_and_save();
                return make_summary(&self.queue, counts, items, true);
            }
            let thread_id = self.queue.items[i].thread_id.clone();
            let kinds = self.queue.items[i].kinds;
            let mut errors: Vec<String> = Vec::new();
            let mut details: Vec<String> = Vec::new();

            if !snapshot_attempted && kinds.migration {
                snapshot_attempted = true;
                let snap_guard = || !is_external_codex_running(&active_child_pid, &running);
                match crate::migration::create_state_db_snapshot(codex_home, &snap_guard) {
                    Ok(snap) => batch_snapshot = Some(snap),
                    Err(e) => {
                        log::warn!("批次起始 state_5.sqlite 快照跳过（将按单任务处理或回退）: {e}");
                    }
                }
            }
            if kinds.migration {
                let explicit_target = self.queue.items[i]
                    .explicit_target()
                    .map(|(tp, tm)| (tp.to_string(), tm.to_string()));
                let source = self.queue.items[i].migration_from.as_deref();
                if let (Some(source), Some((tp, tm))) = (source, explicit_target) {
                    let explicit_info = ModelInfo {
                        default_provider: tp.clone(),
                        default_model: tm.clone(),
                        available_models: [tm.clone()].into_iter().collect(),
                    };
                    let guard = || {
                        if is_external_codex_running(&active_child_pid, &running)
                            || !crate::config::is_provider_model_compatible(&tp, &tm)
                        {
                            return false;
                        }
                        let (_, _, registered) =
                            crate::migration::list_registered_providers(codex_home);
                        registered.iter().any(|p| p.id == tp)
                    };
                    match crate::migration::migrate_with_snapshot(
                        codex_home,
                        &thread_id,
                        source,
                        &explicit_info,
                        &guard,
                        batch_snapshot.as_ref(),
                    ) {
                        Ok(messages) => details.extend(messages),
                        Err(_)
                            if !guard() && !crate::migration::has_pending_migration(codex_home) =>
                        {
                            self.prune_and_save();
                            return make_summary(&self.queue, counts, items, true);
                        }
                        Err(e) => errors.push(format!("更改提供商失败：{e}")),
                    }
                } else {
                    let guard = || {
                        !is_external_codex_running(&active_child_pid, &running)
                            && ModelInfo::load(codex_home).is_some_and(|info| {
                                self.queue.matches_target(&info)
                                    && crate::config::is_provider_model_compatible(
                                        &info.default_provider,
                                        &info.default_model,
                                    )
                            })
                    };
                    match (source, ModelInfo::load(codex_home)) {
                        (Some(source), Some(info))
                            if self.queue.matches_target(&info)
                                && crate::config::is_provider_model_compatible(
                                    &info.default_provider,
                                    &info.default_model,
                                ) =>
                        {
                            match crate::migration::migrate_with_snapshot(
                                codex_home,
                                &thread_id,
                                source,
                                &info,
                                &guard,
                                batch_snapshot.as_ref(),
                            ) {
                                Ok(messages) => details.extend(messages),
                                Err(_)
                                    if !guard()
                                        && !crate::migration::has_pending_migration(codex_home) =>
                                {
                                    self.prune_and_save();
                                    return make_summary(&self.queue, counts, items, true);
                                }
                                Err(e) => errors.push(format!("迁移失败：{e}")),
                            }
                        }
                        _ => errors.push("提供商或目标模型已变化，请重新扫描".to_string()),
                    }
                }
            }
            if kinds.roots
                && errors.is_empty()
                && kinds.migration
                && is_external_codex_running(&active_child_pid, &running)
            {
                self.queue.items[i].kinds.migration = false;
                self.queue.items[i].migration_from = None;
                self.prune_and_save();
                return make_summary(&self.queue, counts, items, true);
            }
            if kinds.roots && errors.is_empty() {
                match repair_stale_roots(codex_home, std::slice::from_ref(&thread_id)) {
                    Ok((0, _)) => details.push("目录失效：扫描已无需修复".to_string()),
                    Ok((n, backup)) => details.push(format!(
                        "目录失效：已处理 {n} 项（备份 {}）",
                        backup.file_name().unwrap_or_default().to_string_lossy()
                    )),
                    Err(e) => errors.push(format!("目录失效修复失败: {e}")),
                }
            }
            if kinds.images && !kinds.migration && errors.is_empty() {
                run_image_slim_pipeline(
                    codex_home,
                    &thread_id,
                    kinds.lineage,
                    &mut details,
                    &mut errors,
                    "",
                );
            } else if kinds.lineage && errors.is_empty() {
                let roots = crate::codex_paths::all_sessions_dirs(codex_home);
                let (fixes, lineage_errors) =
                    crate::repair::repair_lineage_breaks(&thread_id, &roots);
                let mutated = !fixes.is_empty();
                if mutated {
                    details.push(format!("血缘断链：回填 {} 处", fixes.len()));
                    details.extend(fixes);
                }
                let (fatal, warnings): (Vec<_>, Vec<_>) = lineage_errors
                    .into_iter()
                    .partition(crate::repair::LineageIssue::is_fatal);
                for w in &warnings {
                    details.push(format!("血缘警告（跳过）：{w}"));
                }
                errors.extend(fatal.into_iter().map(|i| i.message));
                if mutated {
                    reset_projection_after_mutation(
                        codex_home,
                        &thread_id,
                        &roots,
                        &mut details,
                        &mut errors,
                    );
                }
            }
            let mut skipped = false;
            if kinds.model && !kinds.migration && errors.is_empty() {
                let (target_provider, target, is_explicit) =
                    resolve_effective_model_target(&self.queue.items[i], &self.queue);
                let conflict = crate::model_repair::thread_provider_mismatch(
                    &sessions,
                    &thread_id,
                    &target_provider,
                );
                if conflict.is_some() {
                    skipped = true;
                    details.push("模型：提供商不一致，需要单独迁移。未切换模型".into());
                } else {
                    let target_info_opt = if is_explicit {
                        if !crate::config::is_provider_model_compatible(&target_provider, &target) {
                            errors.push(format!(
                                "目标模型 {target} 与目标提供商 {target_provider} 不兼容"
                            ));
                            None
                        } else {
                            Some(ModelInfo {
                                default_provider: target_provider.clone(),
                                default_model: target.clone(),
                                available_models: [target.clone()].into_iter().collect(),
                            })
                        }
                    } else {
                        let loaded = ModelInfo::load(codex_home);
                        if !loaded.as_ref().is_some_and(|info| {
                            self.queue.matches_target(info)
                                && crate::config::is_provider_model_compatible(
                                    &info.default_provider,
                                    &info.default_model,
                                )
                        }) {
                            if let Some(info) = loaded.as_ref() {
                                if !crate::config::is_provider_model_compatible(
                                    &info.default_provider,
                                    &info.default_model,
                                ) {
                                    self.clear_pending_model_and_migration();
                                    warn_provider_model_mismatch(
                                        &info.default_provider,
                                        &info.default_model,
                                    );
                                }
                            }
                            self.prune_and_save();
                            return make_summary(&self.queue, counts, items, true);
                        }
                        loaded
                    };
                    if let Some(target_info) = target_info_opt {
                        if client.is_none() && spawn_error.is_none() {
                            match codex_exe
                                .ok_or_else(|| "找不到 Codex app-server".to_owned())
                                .and_then(|exe| AppServerClient::spawn(exe, work_cwd))
                            {
                                Ok(c) => {
                                    active_child_pid
                                        .store(c.pid(), std::sync::atomic::Ordering::Release);
                                    client = Some(c);
                                }
                                Err(e) => spawn_error = Some(e),
                            }
                        }
                        if client.is_some() {
                            let target_still_valid = if is_explicit {
                                crate::config::is_provider_model_compatible(
                                    &target_provider,
                                    &target,
                                )
                            } else {
                                // 配置写入、扫描及子进程初始化之间都可能再次切换目标。
                                ModelInfo::load(codex_home).is_some_and(|info| {
                                    self.queue.matches_target(&info)
                                        && crate::config::is_provider_model_compatible(
                                            &info.default_provider,
                                            &info.default_model,
                                        )
                                })
                            };
                            if !target_still_valid
                                || is_external_codex_running(&active_child_pid, &running)
                            {
                                self.prune_and_save();
                                return make_summary(&self.queue, counts, items, true);
                            }
                        }
                        let fast_guard = || {
                            if is_external_codex_running(&active_child_pid, &running) {
                                return false;
                            }
                            if is_explicit {
                                crate::config::is_provider_model_compatible(
                                    &target_provider,
                                    &target,
                                )
                            } else {
                                ModelInfo::load(codex_home).is_some_and(|info| {
                                    self.queue.matches_target(&info)
                                        && crate::config::is_provider_model_compatible(
                                            &info.default_provider,
                                            &info.default_model,
                                        )
                                })
                            }
                        };
                        let step = dispatch_same_provider_model_repair(
                            &target,
                            || {
                                if let Some(c) = client.as_mut() {
                                    let started = std::time::Instant::now();
                                    let res = c.resume_with_overrides(
                                        &thread_id,
                                        Some(&target),
                                        Some(&target_provider),
                                        None,
                                    );
                                    log::info!(
                                        "thread/resume elapsed_ms={}",
                                        started.elapsed().as_millis()
                                    );
                                    Ok(res)
                                } else {
                                    Err(spawn_error
                                        .clone()
                                        .unwrap_or_else(|| "找不到 Codex app-server".to_owned()))
                                }
                            },
                            || {
                                if !snapshot_attempted {
                                    snapshot_attempted = true;
                                    let snap_guard =
                                        || !is_external_codex_running(&active_child_pid, &running);
                                    match crate::migration::create_state_db_snapshot(
                                        codex_home,
                                        &snap_guard,
                                    ) {
                                        Ok(snap) => batch_snapshot = Some(snap),
                                        Err(e) => {
                                            log::warn!(
                                                "批次起始 state_5.sqlite 快照跳过（将按单任务处理或回退）: {e}"
                                            );
                                        }
                                    }
                                }
                                crate::migration::fast_repair_model(
                                    codex_home,
                                    &thread_id,
                                    &target_info,
                                    &fast_guard,
                                    batch_snapshot.as_ref(),
                                )
                            },
                            fast_guard,
                            || crate::migration::has_pending_migration(codex_home),
                        );
                        match step {
                            ModelRepairStep::Done(msgs) => {
                                details.extend(msgs);
                            }
                            ModelRepairStep::Skipped(msg) => {
                                skipped = true;
                                details.push(msg);
                            }
                            ModelRepairStep::RetryLater => {
                                self.queue.items[i].retry_after_ms = now_ms() + 30_000;
                                continue;
                            }
                            ModelRepairStep::Abort => {
                                self.prune_and_save();
                                return make_summary(&self.queue, counts, items, true);
                            }
                            ModelRepairStep::Failed(msg) => errors.push(msg),
                        }
                    }
                }
            }

            let outcome = if !errors.is_empty() {
                let message = errors.join("；");
                details.push(format!("错误：{message}"));
                self.queue.items[i].status = QueueStatus::Failed(message);
                RepairOutcome::Failed
            } else {
                self.queue.items[i].status = QueueStatus::Done;
                if skipped {
                    RepairOutcome::Skipped
                } else {
                    RepairOutcome::Done
                }
            };
            let display_title = display
                .titles
                .get(&thread_id)
                .cloned()
                .or_else(|| self.queue.items[i].title.clone());
            let display_project = display
                .projects
                .get(&thread_id)
                .cloned()
                .or_else(|| self.queue.items[i].project.clone());
            let elapsed_ms = started_item.elapsed().as_millis() as u64;
            let batch_details = details.iter().map(|d| sanitize_batch_detail(d)).collect();
            self.append_history(&RepairRecord {
                thread_id: thread_id.clone(),
                title: display_title.clone(),
                project: display_project.clone(),
                kinds: self.queue.items[i].kinds,
                outcome: outcome.record(&mut counts).into(),
                details,
                executed_at: jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S").to_string(),
                elapsed_ms: Some(elapsed_ms),
            });
            items.push(BatchRepairEntry {
                thread_id: thread_id.clone(),
                title: display_title,
                project: display_project,
                outcome,
                details: batch_details,
            });
            on_progress(counts.settled(), total, &thread_id, outcome, elapsed_ms);
        }
        self.queue.retry_after_ms = 0;
        self.prune_and_save();
        let paused = crate::migration::has_pending_migration(codex_home);
        make_summary(&self.queue, counts, items, paused)
    }
}

fn warn_provider_model_mismatch(provider: &str, model: &str) {
    let safe_provider = crate::server::redact_secret_like_tokens(provider);
    let safe_model = crate::server::redact_secret_like_tokens(model);
    log::warn!(
        "默认模型与当前提供商不匹配，跳过入队与执行 provider={safe_provider} model={safe_model}"
    );
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Codex 进程分类：交互实例（桌面 / CLI，会持有线程状态）与
/// 后台辅助（沙箱服务、computer-use 等，不持有线程状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexProcessKind {
    Interactive,
    AppServer,
    Helper,
    Other,
}

/// 按可执行文件名与完整命令行分类（纯函数，便于测试）。
pub fn classify_codex_process_with_cmd(exe_path: &str, command_line: &str) -> CodexProcessKind {
    let lower = exe_path.to_lowercase().replace('/', "\\");
    let file = lower.rsplit('\\').next().unwrap_or("");
    let args: Vec<_> = command_line
        .split_ascii_whitespace()
        .map(|arg| arg.trim_matches('"'))
        .collect();
    if file.starts_with("codex-windows-sandbox-service")
        || file.starts_with("codex-computer-use")
        || file.starts_with("halcyon")
        || file.starts_with("cx-switch")
    {
        return CodexProcessKind::Helper;
    }
    if file == "chatgpt.exe" || file == "chatgpt" {
        return if args.iter().any(|arg| arg.starts_with("--type=")) {
            CodexProcessKind::Helper
        } else {
            CodexProcessKind::Interactive
        };
    }
    let is_codex = file == "codex.exe" || file == "codex" || file.starts_with("codex-");
    if !is_codex {
        return CodexProcessKind::Other;
    }
    if args.contains(&"app-server") {
        return CodexProcessKind::AppServer;
    }
    if file == "codex.exe" || file == "codex" || lower.contains("openai\\codex") {
        return CodexProcessKind::Interactive;
    }
    if lower.contains("windowsapps\\openai.codex_") {
        return CodexProcessKind::Interactive;
    }
    CodexProcessKind::Other
}

/// 外部 app-server 可能独立持有写入权，自身启动的实例按 PID 排除。
pub fn is_codex_running(exclude_pids: &[u32]) -> bool {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    let mut system = System::new();
    let basic = ProcessRefreshKind::nothing().without_tasks();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, basic);
    let candidates: Vec<_> = system
        .processes()
        .iter()
        .filter(|(pid, process)| {
            let name = process.name().to_string_lossy().to_ascii_lowercase();
            !exclude_pids.contains(&pid.as_u32())
                && (matches!(
                    name.as_str(),
                    "chatgpt.exe" | "chatgpt" | "codex.exe" | "codex"
                ) || name.starts_with("codex-"))
        })
        .map(|(pid, _)| *pid)
        .collect();
    if candidates.is_empty() {
        return false;
    }
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&candidates),
        true,
        basic
            .with_exe(UpdateKind::Always)
            .with_cmd(UpdateKind::Always),
    );
    candidates
        .iter()
        .filter_map(|&pid| system.process(pid))
        .any(|proc_| {
            let exe = proc_
                .exe()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.as_os_str())
                .unwrap_or_else(|| proc_.name())
                .to_string_lossy();
            let cmd = proc_
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            matches!(
                classify_codex_process_with_cmd(&exe, &cmd),
                CodexProcessKind::Interactive | CodexProcessKind::AppServer
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execute_clears_dirty_mismatched_model_and_migration_without_repairing() {
        let dir = tempfile::tempdir().unwrap();
        let codex_home = dir.path().join("codex");
        std::fs::create_dir_all(codex_home.join("sessions")).unwrap();
        std::fs::write(
            codex_home.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"hcy-demo/m-1\"\n",
        )
        .unwrap();

        let mut ar = AutoRepair::load(dir.path());
        ar.queue.target_provider = "openai".to_string();
        ar.queue.target_model = "hcy-demo/m-1".to_string();
        ar.queue.items = vec![
            QueueItem {
                thread_id: "t-dirty-model".to_string(),
                title: None,
                project: None,
                status: QueueStatus::Pending,
                migration_from: None,
                target_provider: None,
                target_model: None,
                automatic: true,
                retry_after_ms: 0,
                kinds: RepairKinds::model_only(),
            },
            QueueItem {
                thread_id: "t-dirty-migration".to_string(),
                title: None,
                project: None,
                status: QueueStatus::Pending,
                migration_from: Some("custom".to_string()),
                target_provider: None,
                target_model: None,
                automatic: true,
                retry_after_ms: 0,
                kinds: RepairKinds {
                    model: false,
                    migration: true,
                    roots: false,
                    lineage: false,
                    images: false,
                },
            },
        ];

        let mut progressed = 0usize;
        let counts = ar.execute_with_probe(
            None,
            dir.path(),
            &codex_home,
            &mut |_, _, _, _, _| progressed += 1,
            |_| false,
        );
        assert_eq!(counts, RepairCounts::default());
        assert_eq!(progressed, 0);
        assert!(ar.queue.items.is_empty(), "脏模型与迁移项必须被清空");
        assert!(AutoRepair::load_history(dir.path()).is_empty());
        let saved: AutoRepairQueue =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(QUEUE_FILE)).unwrap())
                .unwrap();
        assert!(saved.items.is_empty());
    }

    #[test]
    fn manual_enqueue_executes_when_codex_exits_and_logs_history() {
        let dir = tempfile::tempdir().unwrap();
        let codex_home = dir.path().join("codex");
        std::fs::create_dir_all(codex_home.join("sessions")).unwrap();

        let mut ar = AutoRepair::load(dir.path());
        let info = ModelInfo {
            default_model: "same".to_string(),
            default_provider: "openai".to_string(),
            available_models: HashSet::from(["same".to_string()]),
        };
        let task = UnifiedTask {
            thread_id: "manual-roots-task".to_string(),
            title: Some("手动任务".to_string()),
            project: Some("demo".to_string()),
            model_mismatch: None,
            provider_mismatch: None,
            can_migrate: false,
            archived: false,
            stale_roots: vec![crate::roots_repair::StaleRoot {
                path: "/missing/dir".to_string(),
                action: crate::roots_repair::RootAction::Remove,
            }],
            lineage_breaks: vec![],
            oversized_images: 0,
        };
        assert_eq!(ar.enqueue_unified(&info, &[task]), 1);
        assert!(!ar.queue.items[0].automatic);
        ar.save();

        let mut progressed = 0usize;
        let counts = ar.execute_with_probe(
            None,
            dir.path(),
            &codex_home,
            &mut |_, _, _, _, _| progressed += 1,
            |_| false,
        );
        assert_eq!(counts.done, 1);
        assert_eq!(counts.failed, 0);
        assert_eq!(counts.skipped, 0);
        assert_eq!(progressed, 1);
        assert!(ar.queue.items.is_empty());

        let history = AutoRepair::load_history(dir.path());
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].thread_id, "manual-roots-task");
        assert_eq!(history[0].outcome, "done");
    }

    #[test]
    fn same_provider_model_repair_prefers_app_server_without_calling_fast_path() {
        let mut fast_called = false;
        let step = dispatch_same_provider_model_repair(
            "gpt-new",
            || Ok(Ok(())),
            || {
                fast_called = true;
                Ok(crate::migration::FastRepairOutcome::Done(vec![
                    "fast".into()
                ]))
            },
            || true,
            || false,
        );
        assert!(!fast_called);
        assert_eq!(
            step,
            ModelRepairStep::Done(vec![
                "模型：已切换为 gpt-new（路径：app-server）".to_string()
            ])
        );
    }

    #[test]
    fn same_provider_model_repair_never_falls_back_on_app_server_rejection() {
        let cases = [
            (
                "thread already has an active writer".to_string(),
                ModelRepairStep::RetryLater,
            ),
            (
                "cannot change this thread's model provider".to_string(),
                ModelRepairStep::Skipped(
                    "模型：提供商不一致，需要单独迁移。未切换模型".to_string(),
                ),
            ),
            (
                "rpc rejected".to_string(),
                ModelRepairStep::Failed("模型修复失败: rpc rejected".to_string()),
            ),
        ];
        for (err, expected) in cases {
            let mut fast_called = false;
            let step = dispatch_same_provider_model_repair(
                "gpt-new",
                || Ok(Err(err.clone())),
                || {
                    fast_called = true;
                    Ok(crate::migration::FastRepairOutcome::Done(vec![
                        "fast".into()
                    ]))
                },
                || true,
                || false,
            );
            assert!(!fast_called, "must not fall back on server error: {err}");
            assert_eq!(step, expected);
        }
    }

    #[test]
    fn same_provider_model_repair_falls_back_to_fast_path_when_app_server_unavailable() {
        let step_done = dispatch_same_provider_model_repair(
            "gpt-new",
            || Err("找不到 Codex app-server".to_string()),
            || {
                Ok(crate::migration::FastRepairOutcome::Done(vec![
                    "模型：已切换为 gpt-new（路径：fast）".to_string(),
                ]))
            },
            || true,
            || false,
        );
        assert_eq!(
            step_done,
            ModelRepairStep::Done(vec![
                "模型：app-server 不可用，已回退本地快路径（原因：找不到 Codex app-server）"
                    .to_string(),
                "模型：已切换为 gpt-new（路径：fast）".to_string(),
            ])
        );

        let step_fb = dispatch_same_provider_model_repair(
            "gpt-new",
            || Err("找不到 Codex app-server".to_string()),
            || {
                Ok(crate::migration::FastRepairOutcome::Fallback(
                    "分片格式不支持".to_string(),
                ))
            },
            || true,
            || false,
        );
        assert_eq!(
            step_fb,
            ModelRepairStep::Failed(
                "模型修复失败：app-server 不可用（找不到 Codex app-server），快路径回退（分片格式不支持）"
                    .to_string()
            )
        );
    }

    #[test]
    fn enqueue_provider_change_allows_same_provider_model_switch_and_skips_identical() {
        let dir = tempfile::tempdir().unwrap();
        let codex_home = dir.path().join("codex");
        let sessions = crate::codex_paths::sessions_dir(&codex_home);
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            codex_home.join("config.toml"),
            "model_provider = \"halcyon\"\nmodel = \"hcy-demo/m1\"\n\n[model_providers.halcyon]\nname = \"Codex Switch\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
        )
        .unwrap();

        let id_switch = "019a0000-0000-7000-8000-000000000101";
        let id_same = "019a0000-0000-7000-8000-000000000102";
        // 即使包含复杂检查点，同提供商换模型也应允许入队（走官方 app-server）。
        let complex_rollout =
            sessions.join(format!("rollout-2026-01-01T00-00-01-{id_switch}.jsonl"));
        std::fs::write(
            &complex_rollout,
            format!(
                "{}\n{}\n",
                serde_json::json!({
                    "type": "session_meta",
                    "payload": { "id": id_switch, "cwd": ws.to_string_lossy(), "model_provider": "halcyon" }
                }),
                serde_json::json!({
                    "type": "compacted",
                    "payload": { "message": "", "retained_context": { "k": 1 } }
                })
            ),
        )
        .unwrap();
        let same_rollout = sessions.join(format!("rollout-2026-01-01T00-00-02-{id_same}.jsonl"));
        std::fs::write(
            &same_rollout,
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "session_meta",
                    "payload": { "id": id_same, "cwd": ws.to_string_lossy(), "model_provider": "halcyon" }
                })
            ),
        )
        .unwrap();

        let db = rusqlite::Connection::open(codex_home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT,
                model_provider TEXT,
                model TEXT,
                cwd TEXT,
                reasoning_effort TEXT,
                project_id TEXT,
                thread_source TEXT,
                archived INTEGER,
                created_at INTEGER,
                updated_at INTEGER,
                title TEXT,
                name TEXT
            );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, 'halcyon', 'hcy-demo/m1', ?3, 'medium', NULL, 'user', 0, 1, 1, 't1', 't1')",
            rusqlite::params![id_switch, complex_rollout.to_string_lossy(), ws.to_string_lossy()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, 'halcyon', 'hcy-demo/m2', ?3, 'medium', NULL, 'user', 0, 1, 1, 't2', 't2')",
            rusqlite::params![id_same, same_rollout.to_string_lossy(), ws.to_string_lossy()],
        )
        .unwrap();

        let mut ar = AutoRepair::load(dir.path());
        ar.queue.target_provider = "openai".to_string();
        ar.queue.target_model = "gpt-5".to_string();
        let report = ar
            .enqueue_provider_change(
                &codex_home,
                &[id_switch.to_string(), id_same.to_string()],
                "halcyon",
                "hcy-demo/m2",
            )
            .unwrap();
        assert_eq!(report.enqueued, 1);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].thread_id, id_same);
        assert_eq!(report.skipped[0].reason, "已是目标提供商和模型，无需更改");

        let item = ar
            .queue
            .items
            .iter()
            .find(|i| i.thread_id == id_switch)
            .unwrap();
        assert!(item.kinds.model);
        assert!(!item.kinds.migration);
        assert_eq!(item.migration_from, None);
        assert_eq!(item.target_provider.as_deref(), Some("halcyon"));
        assert_eq!(item.target_model.as_deref(), Some("hcy-demo/m2"));

        // resolve_effective_model_target 优先返回显式目标，不受全局 target_model 影响。
        let (eff_p, eff_m, is_explicit) = resolve_effective_model_target(item, &ar.queue);
        assert!(is_explicit);
        assert_eq!(eff_p, "halcyon");
        assert_eq!(eff_m, "hcy-demo/m2");

        // 顶部兼容性清理不得误清显式目标项。
        assert!(!ar.has_pending_model_or_migration());
        ar.queue.target_provider = "halcyon".to_string();
        ar.queue.target_model = "incompatible-model".to_string();
        ar.clear_pending_model_and_migration();
        assert_eq!(ar.queue.items.len(), 1);

        // 重复入队同一显式模型变更应被跳过。
        let dup = ar
            .enqueue_provider_change(
                &codex_home,
                &[id_switch.to_string()],
                "halcyon",
                "hcy-demo/m2",
            )
            .unwrap();
        assert_eq!(dup.enqueued, 0);
        assert_eq!(dup.skipped[0].reason, "已在待执行队列中");

        // 改为另一模型应原地替换。
        let repl = ar
            .enqueue_provider_change(
                &codex_home,
                &[id_switch.to_string()],
                "halcyon",
                "hcy-demo/m3",
            )
            .unwrap();
        assert_eq!(repl.enqueued, 1);
        assert_eq!(ar.queue.items.len(), 1);
        assert_eq!(
            ar.queue.items[0].target_model.as_deref(),
            Some("hcy-demo/m3")
        );
    }

    #[test]
    fn explicit_same_provider_model_target_dispatches_to_app_server_independently_of_global_queue()
    {
        let mut queue = AutoRepairQueue {
            target_provider: "openai".to_string(),
            target_model: "gpt-global".to_string(),
            retry_after_ms: 0,
            items: vec![QueueItem {
                thread_id: "t-explicit".to_string(),
                title: None,
                project: None,
                status: QueueStatus::Pending,
                migration_from: None,
                target_provider: Some("halcyon".to_string()),
                target_model: Some("hcy-demo/m2".to_string()),
                automatic: false,
                retry_after_ms: 0,
                kinds: RepairKinds::model_only(),
            }],
        };
        let (eff_p, eff_m, is_explicit) = resolve_effective_model_target(&queue.items[0], &queue);
        assert!(is_explicit);
        assert_eq!(eff_p, "halcyon");
        assert_eq!(eff_m, "hcy-demo/m2");
        let mut fast_called = false;
        let step = dispatch_same_provider_model_repair(
            &eff_m,
            || Ok(Ok(())),
            || {
                fast_called = true;
                Ok(crate::migration::FastRepairOutcome::Done(vec![]))
            },
            || true,
            || false,
        );
        assert!(!fast_called);
        assert_eq!(
            step,
            ModelRepairStep::Done(vec![
                "模型：已切换为 hcy-demo/m2（路径：app-server）".to_string()
            ])
        );
        // 确认队列全局目标未被改动。
        queue.items[0].status = QueueStatus::Done;
        assert_eq!(queue.target_model, "gpt-global");
    }

    #[test]
    fn execute_with_probe_summary_collects_counts_and_sanitized_details() {
        assert_eq!(
            sanitize_batch_detail(r"备份 C:\secret\path\rollout-1.bak"),
            "备份 rollout-1.bak"
        );
        let dir = tempfile::tempdir().unwrap();
        let codex_home = dir.path().join("codex");
        std::fs::create_dir_all(codex_home.join("sessions")).unwrap();

        let mut ar = AutoRepair::load(dir.path());
        ar.queue.target_provider = "openai".to_string();
        ar.queue.target_model = "gpt-5".to_string();
        ar.queue.items = vec![
            QueueItem {
                thread_id: "t-done".to_string(),
                title: Some("正常目录修复".to_string()),
                project: Some("demo".to_string()),
                status: QueueStatus::Pending,
                migration_from: None,
                target_provider: None,
                target_model: None,
                automatic: false,
                retry_after_ms: 0,
                kinds: RepairKinds {
                    model: false,
                    migration: false,
                    roots: true,
                    lineage: false,
                    images: false,
                },
            },
            QueueItem {
                thread_id: "t-fail".to_string(),
                title: Some("模型不兼容".to_string()),
                project: Some("demo".to_string()),
                status: QueueStatus::Pending,
                migration_from: None,
                target_provider: Some("openai".to_string()),
                target_model: Some("hcy-bad/model".to_string()),
                automatic: false,
                retry_after_ms: 0,
                kinds: RepairKinds::model_only(),
            },
        ];

        let summary = ar.execute_with_probe_summary(
            None,
            dir.path(),
            &codex_home,
            &mut |_, _, _, _, _| {},
            |_| false,
        );
        assert_eq!(summary.done, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.remaining, 0);
        assert!(!summary.paused);
        assert_eq!(summary.items.len(), 2);
        assert_eq!(summary.items[0].thread_id, "t-done");
        assert_eq!(summary.items[0].outcome, RepairOutcome::Done);
        assert!(!summary.items[0].details.is_empty());
        assert_eq!(summary.items[1].thread_id, "t-fail");
        assert_eq!(summary.items[1].outcome, RepairOutcome::Failed);
        assert!(summary.items[1]
            .details
            .iter()
            .any(|d| d.contains("不兼容")));
    }

    #[test]
    fn explicit_target_and_non_coexistence_between_global_and_explicit_items() {
        let mk = |tp: Option<&str>, tm: Option<&str>| QueueItem {
            thread_id: "t1".to_string(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: tp.map(str::to_string),
            target_model: tm.map(str::to_string),
            automatic: false,
            retry_after_ms: 0,
            kinds: RepairKinds::model_only(),
        };
        assert_eq!(mk(None, None).explicit_target(), None);
        assert_eq!(mk(Some("halcyon"), None).explicit_target(), None);
        assert_eq!(mk(Some("halcyon"), Some("   ")).explicit_target(), None);
        assert_eq!(
            mk(Some(" halcyon "), Some(" hcy-demo/m1 ")).explicit_target(),
            Some(("halcyon", "hcy-demo/m1"))
        );

        let dir = tempfile::tempdir().unwrap();
        let codex_home = dir.path().join("codex");
        let sessions = crate::codex_paths::sessions_dir(&codex_home);
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            codex_home.join("config.toml"),
            "model_provider = \"halcyon\"\nmodel = \"hcy-demo/m1\"\n\n[model_providers.halcyon]\nname = \"Codex Switch\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
        )
        .unwrap();
        let tid = "019a0000-0000-7000-8000-000000000201";
        let rollout = sessions.join(format!("rollout-2026-01-01T00-00-01-{tid}.jsonl"));
        std::fs::write(
            &rollout,
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "session_meta",
                    "payload": { "id": tid, "cwd": ws.to_string_lossy(), "model_provider": "halcyon" }
                })
            ),
        )
        .unwrap();
        let db = rusqlite::Connection::open(codex_home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY, rollout_path TEXT, model_provider TEXT, model TEXT,
                cwd TEXT, reasoning_effort TEXT, project_id TEXT, thread_source TEXT,
                archived INTEGER, created_at INTEGER, updated_at INTEGER, title TEXT, name TEXT
            );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, 'halcyon', 'hcy-demo/m1', ?3, 'medium', NULL, 'user', 0, 1, 1, 't1', 't1')",
            rusqlite::params![tid, rollout.to_string_lossy(), ws.to_string_lossy()],
        )
        .unwrap();

        let mut ar = AutoRepair::load(dir.path());
        ar.queue.target_provider = "halcyon".to_string();
        ar.queue.target_model = "hcy-demo/m1".to_string();
        // 先放一个同 thread_id 的全局目标项
        ar.queue.items.push(QueueItem {
            thread_id: tid.to_string(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: None,
            target_model: None,
            automatic: false,
            retry_after_ms: 0,
            kinds: RepairKinds::model_only(),
        });
        // enqueue_provider_change 应替换掉旧全局项，只保留 1 条显式项。
        let report = ar
            .enqueue_provider_change(&codex_home, &[tid.to_string()], "halcyon", "hcy-demo/m2")
            .unwrap();
        assert_eq!(report.enqueued, 1);
        assert_eq!(ar.queue.items.len(), 1);
        assert_eq!(
            ar.queue.items[0].explicit_target(),
            Some(("halcyon", "hcy-demo/m2"))
        );

        // enqueue_unified 不得剥离、合并或与显式项共存。
        let info = ModelInfo {
            default_provider: "openai".to_string(),
            default_model: "gpt-5".to_string(),
            available_models: HashSet::from(["gpt-5".to_string()]),
        };
        let touched = ar.enqueue_unified(
            &info,
            &[UnifiedTask {
                thread_id: tid.to_string(),
                title: None,
                project: None,
                model_mismatch: Some("hcy-demo/m1".to_string()),
                provider_mismatch: Some("halcyon".to_string()),
                can_migrate: true,
                archived: false,
                stale_roots: vec![crate::roots_repair::StaleRoot {
                    path: "/missing".to_string(),
                    action: crate::roots_repair::RootAction::Remove,
                }],
                lineage_breaks: vec![],
                oversized_images: 2,
            }],
        );
        assert_eq!(touched, 0);
        assert_eq!(ar.queue.items.len(), 1);
        assert_eq!(
            ar.queue.items[0].explicit_target(),
            Some(("halcyon", "hcy-demo/m2"))
        );
        assert!(ar.queue.items[0].kinds.model);
        assert!(!ar.queue.items[0].kinds.roots);
    }

    #[test]
    fn dynamic_child_pid_exclusion_updates_across_guards() {
        let active_pid = std::sync::atomic::AtomicU32::new(0);
        let seen = std::cell::RefCell::new(Vec::<Vec<u32>>::new());
        let probe = |exclude: &[u32]| {
            seen.borrow_mut().push(exclude.to_vec());
            false
        };
        let guard = || is_external_codex_running(&active_pid, &probe);
        assert!(!guard());
        active_pid.store(4242, std::sync::atomic::Ordering::Release);
        assert!(!guard());
        assert_eq!(*seen.borrow(), vec![vec![], vec![4242]]);
    }

    #[test]
    fn enqueue_image_slim_validates_plain_images_archived_and_explicit_targets() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let sessions = crate::codex_paths::sessions_dir(home);
        let archived = crate::codex_paths::archived_sessions_dir(home);
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archived).unwrap();

        let big = "I".repeat(70 * 1024);
        let make_img_rollout = |path: &Path, tid: &str, count: usize| {
            let mut lines = vec![format!(
                r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}"}}}}"#
            )];
            for i in 0..count {
                lines.push(format!(
                    r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"response_item","payload":{{"type":"function_call_output","call_id":"c{i}","output":[{{"type":"input_image","image_url":"data:image/png;base64,{big}"}}]}}}}"#
                ));
            }
            std::fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
        };

        let id_ok = "019e0000-0000-7000-8000-000000000001";
        let id_small = "019e0000-0000-7000-8000-000000000002";
        let id_archived = "019e0000-0000-7000-8000-000000000003";
        let id_explicit = "019e0000-0000-7000-8000-000000000004";
        make_img_rollout(
            &sessions.join(format!("rollout-2026-09-21T00-00-01-{id_ok}.jsonl")),
            id_ok,
            6,
        );
        make_img_rollout(
            &sessions.join(format!("rollout-2026-09-21T00-00-02-{id_small}.jsonl")),
            id_small,
            3,
        );
        make_img_rollout(
            &archived.join(format!("rollout-2026-09-21T00-00-03-{id_archived}.jsonl")),
            id_archived,
            6,
        );
        make_img_rollout(
            &sessions.join(format!("rollout-2026-09-21T00-00-04-{id_explicit}.jsonl")),
            id_explicit,
            6,
        );

        let mut ar = AutoRepair::load(home);
        ar.queue.items.push(QueueItem {
            thread_id: id_explicit.to_string(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: Some("halcyon".to_string()),
            target_model: Some("hcy-demo/m1".to_string()),
            automatic: false,
            retry_after_ms: 0,
            kinds: RepairKinds::model_only(),
        });

        let report = ar
            .enqueue_image_slim(
                home,
                &[
                    id_ok.to_string(),
                    id_small.to_string(),
                    id_archived.to_string(),
                    id_explicit.to_string(),
                    "missing-id".to_string(),
                ],
            )
            .unwrap();
        assert_eq!(report.enqueued, 1);
        assert_eq!(report.skipped.len(), 4);
        assert!(ar
            .queue
            .items
            .iter()
            .any(|i| i.thread_id == id_ok && i.kinds.images && !i.kinds.model && !i.kinds.migration));
        assert!(ar
            .queue
            .items
            .iter()
            .any(|i| i.thread_id == id_explicit && !i.kinds.images && i.explicit_target().is_some()));

        // 重复入队同一任务应被跳过。
        let dup = ar.enqueue_image_slim(home, &[id_ok.to_string()]).unwrap();
        assert_eq!(dup.enqueued, 0);
        assert_eq!(dup.skipped.len(), 1);
    }

    #[test]
    fn image_slim_pipeline_skips_projection_reset_when_no_changes_and_dedups_lineage() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let sessions = crate::codex_paths::sessions_dir(home);
        std::fs::create_dir_all(&sessions).unwrap();

        let tid = "019c0000-0000-7000-8000-000000000303";
        let db_path = home.join("thread_history_1.sqlite");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE thread_items (thread_id TEXT, body TEXT);
             CREATE TABLE thread_turns (thread_id TEXT, turn TEXT);
             CREATE TABLE thread_realtime_items (thread_id TEXT, body TEXT);
             CREATE TABLE thread_history_projection_state (thread_id TEXT, next_rollout_byte_offset INTEGER);",
        )
        .unwrap();
        conn.execute("INSERT INTO thread_items VALUES (?1, 'keep')", [tid])
            .unwrap();
        drop(conn);

        // 1) 无需瘦身（0 张超限图）→ 不创建投影备份、不清投影行
        let shard = sessions.join(format!("rollout-2026-09-21T00-00-00-{tid}.jsonl"));
        std::fs::write(
            &shard,
            format!(
                "{}\n",
                serde_json::json!({"type": "session_meta", "payload": {"id": tid}})
            ),
        )
        .unwrap();
        let mut details = Vec::new();
        let mut errors = Vec::new();
        run_image_slim_pipeline(home, tid, true, &mut details, &mut errors, "");
        assert!(errors.is_empty());
        let proj_backups_0 = std::fs::read_dir(home)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".bak-projection-"))
            .count();
        assert_eq!(proj_backups_0, 0, "slimmed == 0 且无血缘改动时不得重置投影");

        // 2) 超过 5 张大图 + 子分片 + 同时开启 lineage 校验 → 仅做 1 次投影重置，且血缘回填不重复报错/回填
        let big = "Z".repeat(70 * 1024);
        let mut lines = vec![format!(
            r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}"}}}}"#
        )];
        for i in 0..7 {
            lines.push(format!(
                r#"{{"timestamp":"2026-09-21T00:00:00Z","ordinal":{},"type":"response_item","payload":{{"type":"function_call_output","call_id":"c{i}","output":[{{"type":"input_image","image_url":"data:image/png;base64,{big}"}}]}}}}"#,
                i + 1
            ));
        }
        let content = format!("{}\n", lines.join("\n"));
        std::fs::write(&shard, &content).unwrap();
        let child = sessions.join(format!("rollout-2026-09-21T00-00-00-{tid}_c1.jsonl"));
        std::fs::write(
            &child,
            format!(
                r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}","history_base":{{"thread_id":"{tid}","end_ordinal_exclusive":8,"end_byte_offset":{}}}}}}}"#,
                content.len()
            ) + "\n",
        )
        .unwrap();

        details.clear();
        errors.clear();
        run_image_slim_pipeline(home, tid, true, &mut details, &mut errors, "");
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        let proj_backups_1 = std::fs::read_dir(home)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".bak-projection-"))
            .count();
        assert_eq!(proj_backups_1, 1, "应仅重置一次投影库");
        assert_eq!(
            details
                .iter()
                .filter(|d| d.starts_with("血缘回填 "))
                .count(),
            1,
            "血缘回填只应记录一次"
        );
    }
}
