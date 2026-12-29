//! 修复队列状态与入队/取消/合并：队列类型、持久化加载保存、入队校验与子代理验收闸门。

use super::{clean_path_string, warn_provider_model_mismatch, AutoRepair};
use crate::rewrite::ModelInfo;
use crate::unified_scan::UnifiedTask;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

pub(super) const QUEUE_FILE: &str = "auto-repair-queue.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum QueueStatus {
    Pending,
    Done,
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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
    /// 独立「工作目录修复」的目标目录；仅当 `kinds.cwd = true` 时使用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_cwd: Option<String>,
    /// 子代理任务迁移需先通过隔离 Codex 副本验收；未放行前保持 Pending 不执行。
    #[serde(default)]
    pub requires_validation: bool,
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
    /// 独立工作目录修复（旧队列文件无此字段时按 false 兼容）。
    #[serde(default)]
    pub cwd: bool,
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
            cwd: false,
            roots: false,
            lineage: false,
            images: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.model && !self.migration && !self.cwd && !self.roots && !self.lineage && !self.images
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
    /// 图片瘦身显式逐图选择：thread_id -> 最终 slim 集合与源指纹。
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub image_slim_selections:
        std::collections::BTreeMap<String, crate::image_slim::ImageSlimSelection>,
}

pub(super) fn prune_image_selections(queue: &mut AutoRepairQueue) {
    let active: std::collections::HashSet<String> = queue
        .items
        .iter()
        .filter(|i| i.status == QueueStatus::Pending && i.kinds.images)
        .map(|i| i.thread_id.clone())
        .collect();
    queue
        .image_slim_selections
        .retain(|tid, _| active.contains(tid));
}

/// 不变工作字段精确一致（不含 kinds 收缩与执行期状态/retry_after_ms/展示标题）。
fn same_batch_item_core_identity(orig: &QueueItem, other: &QueueItem) -> bool {
    orig.thread_id == other.thread_id
        && orig.target_provider == other.target_provider
        && orig.target_model == other.target_model
        && orig.target_cwd == other.target_cwd
        && orig.requires_validation == other.requires_validation
        && orig.automatic == other.automatic
}

fn migration_from_compatible(orig: &QueueItem, other: &QueueItem) -> bool {
    orig.migration_from == other.migration_from || other.migration_from.is_none()
}

/// 先精确身份：不变字段 + `kinds` 完全相等。
fn same_batch_item_exact(orig: &QueueItem, other: &QueueItem) -> bool {
    same_batch_item_core_identity(orig, other)
        && orig.kinds == other.kinds
        && migration_from_compatible(orig, other)
}

/// 再剩余 kinds 子集身份：worker 剩余 `kinds` 为原 `kinds` 的收缩子集（含 migration 降级）。
fn same_batch_item_subset(orig: &QueueItem, other: &QueueItem) -> bool {
    same_batch_item_core_identity(orig, other)
        && (!other.kinds.model || orig.kinds.model)
        && (!other.kinds.migration || orig.kinds.migration)
        && (!other.kinds.cwd || orig.kinds.cwd)
        && (!other.kinds.roots || orig.kinds.roots)
        && (!other.kinds.lineage || orig.kinds.lineage)
        && (!other.kinds.images || orig.kinds.images)
        && migration_from_compatible(orig, other)
}

/// 原批次槽位对应的 worker 剩余状态。
#[derive(Clone, Copy)]
enum BatchOrigRemainder {
    /// 已结算/被 worker 移除，合并时从队列移除。
    Settled,
    /// 唯一配对到 worker 剩余 Pending 项（携带收缩后的 kinds 与 retry_after_ms）。
    RemainingWorker(usize),
    /// 子集匹配存在多候选/竞争歧义：保守保留当前队列原项，不覆盖不删选择。
    KeepLive,
}

impl AutoRepairQueue {
    pub(super) fn matches_target(&self, info: &ModelInfo) -> bool {
        self.target_model == info.default_model && self.target_provider == info.default_provider
    }

    pub(super) fn set_target(&mut self, info: &ModelInfo) {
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
            .filter(|i| {
                i.status == QueueStatus::Pending
                    && !i.requires_validation
                    && i.retry_after_ms <= now
            })
            .count()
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
        prune_image_selections(&mut queue);
        let ar = Self {
            data_dir: data_dir.to_path_buf(),
            queue,
            halcyon_models: None,
            live_halcyon_models_provider: None,
        };
        if dropped {
            ar.save();
        }
        ar
    }

    /// 注入当前启用的 Halcyon 聚合模型 ID（来自代理当前启用路由），供同提供商非显式模型修复校验目标。
    pub fn set_halcyon_models(&mut self, models: std::collections::HashSet<String>) {
        self.halcyon_models = Some(models);
    }

    /// 注入动态 live Halcyon 聚合模型来源：每次执行复核实时调用，覆盖批次中途路由变化。
    pub fn set_live_halcyon_models_provider<F>(&mut self, provider: F)
    where
        F: Fn() -> Option<std::collections::HashSet<String>> + Send + Sync + 'static,
    {
        self.live_halcyon_models_provider = Some(std::sync::Arc::new(provider));
    }

    pub fn save(&self) {
        let path = self.data_dir.join(QUEUE_FILE);
        let _ = std::fs::create_dir_all(&self.data_dir);
        let mut snapshot = self.queue.clone();
        prune_image_selections(&mut snapshot);
        if let Ok(text) = serde_json::to_string_pretty(&snapshot) {
            // 批次 worker 与外部调用方可能并发落盘：唯一临时名避免共享 .tmp 相互覆盖或 rename 失败。
            let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
            if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    pub(super) fn has_pending_non_explicit_migration(&self) -> bool {
        self.queue.items.iter().any(|item| {
            item.status == QueueStatus::Pending
                && !item.requires_validation
                && item.explicit_target().is_none()
                && item.kinds.migration
        })
    }

    pub(super) fn clear_pending_model_and_migration(&mut self) -> usize {
        self.queue.retry_after_ms = 0;
        let mut cleared = 0;
        self.queue.items.retain_mut(|item| {
            if item.status == QueueStatus::Pending
                && !item.requires_validation
                && item.explicit_target().is_none()
            {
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
        let inventory = crate::task_center::list_tasks_meta(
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
        let raw_db_models = crate::task_center::db_provider_model_map(codex_home);

        // 与前端一致的后端硬门禁：子代理与普通任务不得混入同一批更改提供商，
        // 绕过 UI 直接调用也不能写队列；纯子代理批次仍需逐条副本验收后放行。
        let mut has_subagent = false;
        let mut has_non_subagent = false;
        for raw_id in thread_ids {
            let tid = raw_id.trim();
            if let Some(task) = by_id.get(tid) {
                if task.source == "subagent" {
                    has_subagent = true;
                } else {
                    has_non_subagent = true;
                }
            }
        }
        if has_subagent && has_non_subagent {
            return Err("子代理任务与普通任务不能混入同一批更改提供商，请分开提交".to_string());
        }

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
            if self.queue.items.iter().any(|item| {
                item.thread_id == tid && item.status == QueueStatus::Pending && item.kinds.cwd
            }) {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "请先完成或取消该任务的工作目录修复，再更改提供商".to_string(),
                });
                continue;
            }
            let raw_pair = raw_db_models.get(tid);
            let raw_provider = raw_pair.and_then(|p| p.0.clone());
            let raw_model = raw_pair.and_then(|p| p.1.clone());
            // 源 provider 当前语义用已解析的 TaskSummary.model_provider（DB 缺失已回退权威）。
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
                // 仅当有效值与原始 DB 证据都已是目标提供商/模型时才允许 no-op；不一致交执行复核。
                let both_already_target = task.model.as_deref() == Some(tm)
                    && raw_provider.as_deref() == Some(tp)
                    && raw_model.as_deref() == Some(tm);
                if both_already_target {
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
                    target_cwd: None,
                    requires_validation: task.source == "subagent",
                    automatic: false,
                    retry_after_ms: 0,
                    kinds: RepairKinds {
                        model: true,
                        migration: false,
                        cwd: false,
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
                target_cwd: None,
                requires_validation: task.source == "subagent",
                automatic: false,
                retry_after_ms: 0,
                kinds: RepairKinds {
                    model: false,
                    migration: true,
                    cwd: false,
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

    /// 副本验收通过后放行指定的待验收迁移项（只放行 Pending 且 requires_validation=true 的项）。
    pub fn approve_subagent_migration(&mut self, thread_ids: &[String]) -> usize {
        let wanted: HashSet<&str> = thread_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if wanted.is_empty() {
            return 0;
        }
        let mut approved = 0usize;
        for item in self.queue.items.iter_mut() {
            if item.requires_validation
                && item.status == QueueStatus::Pending
                && wanted.contains(item.thread_id.as_str())
            {
                item.requires_validation = false;
                approved += 1;
            }
        }
        if approved > 0 {
            self.save();
        }
        approved
    }

    /// 独立「工作目录修复」入队：仅接受当前工作目录确实失效的任务。
    /// 目标目录必须已经存在；不自动创建目录，也不把它并入更改提供商流程。
    pub fn enqueue_cwd_repair(
        &mut self,
        codex_home: &Path,
        thread_ids: &[String],
        target_cwd: &str,
    ) -> Result<ProviderChangeReport, String> {
        let raw_target = target_cwd.trim();
        if raw_target.is_empty() {
            return Err("请选择要修复到的工作目录".to_string());
        }
        let target_path = Path::new(raw_target);
        if !target_path.is_absolute()
            || target_path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
            || crate::migration::is_network_path(target_path)
        {
            return Err("目标工作目录必须是本机绝对路径，且不能包含父级跳转或网络路径".to_string());
        }
        let canonical = target_path
            .canonicalize()
            .map_err(|_| "目标目录不存在或不可访问，请选择一个已有目录".to_string())?;
        if !canonical.is_dir() || crate::migration::is_network_path(&canonical) {
            return Err("目标路径不是有效的本机目录".to_string());
        }
        let clean_target = clean_path_string(&canonical);
        if crate::migration::has_pending_migration(codex_home) {
            return Err("发现未完成的迁移，请先核对相邻备份并恢复".to_string());
        }

        let inventory = crate::task_center::list_tasks_meta(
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
                    reason: "已归档任务不可修复工作目录，请先取消归档".to_string(),
                });
                continue;
            }
            if task.source == "guardian_review" {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "自动审查任务不支持工作目录修复".to_string(),
                });
                continue;
            }
            if task.cwd_exists != Some(false) {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "仅支持工作目录确实失效的任务".to_string(),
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
                    title: task.title.clone(),
                    reason: "该任务已有待执行的提供商/模型变更，请先完成或取消".to_string(),
                });
                continue;
            }
            if self.queue.items.iter().any(|item| {
                item.thread_id == tid && item.status == QueueStatus::Pending && !item.kinds.cwd
            }) {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "该任务已有其他待执行修复，请先完成或取消".to_string(),
                });
                continue;
            }

            // 同一目录修复重复提交时只更新目标目录，不新增重复项。
            self.queue.items.retain(|item| {
                !(item.thread_id == tid && item.status == QueueStatus::Pending && item.kinds.cwd)
            });
            self.queue.items.push(QueueItem {
                thread_id: tid.to_string(),
                title: task.title.clone(),
                project: task.project.clone(),
                status: QueueStatus::Pending,
                migration_from: None,
                target_provider: None,
                target_model: None,
                target_cwd: Some(clean_target.clone()),
                requires_validation: false,
                automatic: false,
                retry_after_ms: 0,
                kinds: RepairKinds {
                    model: false,
                    migration: false,
                    cwd: true,
                    roots: false,
                    lineage: false,
                    images: false,
                },
            });
            enqueued += 1;
        }
        if enqueued > 0 {
            self.save();
        }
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
            if self.queue.items.iter().any(|item| {
                item.thread_id == tid && item.status == QueueStatus::Pending && item.kinds.cwd
            }) {
                skipped.push(ProviderChangeSkip {
                    thread_id: tid.to_string(),
                    title: task.title.clone(),
                    reason: "请先完成或取消该任务的工作目录修复".to_string(),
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
                    target_cwd: None,
                    requires_validation: false,
                    automatic: false,
                    retry_after_ms: 0,
                    kinds: RepairKinds {
                        model: false,
                        migration: false,
                        cwd: false,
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

    /// 按预览选择入队图片瘦身：后端重算默认并校验指纹与全部 imageId，任一不一致 fail closed 且不写队列。
    /// 队列持久化最终选中的 slim 图片集合；无实际 slim 选择或已在队列时返回 enqueued=0 且不写队列。
    pub fn enqueue_image_slim_selection(
        &mut self,
        codex_home: &Path,
        thread_id: &str,
        source_fingerprint: &str,
        overrides: &[crate::image_slim::ImageSlimOverride],
    ) -> Result<ProviderChangeReport, String> {
        if crate::migration::has_pending_migration(codex_home) {
            return Err("发现未完成的迁移，请先核对相邻备份并恢复".to_string());
        }
        let resolved = crate::image_slim::resolve_image_selection(
            codex_home,
            thread_id,
            source_fingerprint,
            overrides,
        )?;
        let tid = resolved.thread_id.clone();
        let skipped_report = |reason: &str| ProviderChangeReport {
            enqueued: 0,
            skipped: vec![ProviderChangeSkip {
                thread_id: tid.clone(),
                title: resolved.title.clone(),
                reason: reason.to_string(),
            }],
        };
        if resolved.slim_image_ids.is_empty() {
            return Ok(skipped_report("未选择需要瘦身的图片，未加入队列"));
        }
        if self.queue.items.iter().any(|item| {
            item.thread_id == tid && item.status == QueueStatus::Pending && item.kinds.images
        }) {
            let same = self
                .queue
                .image_slim_selections
                .get(&tid)
                .is_some_and(|prev| {
                    prev.slim_image_ids == resolved.slim_image_ids
                        && prev.source_fingerprint == resolved.source_fingerprint
                });
            return Ok(skipped_report(if same {
                "相同图片瘦身选择已在待执行队列中"
            } else {
                "该任务已有待执行的图片瘦身项，请先执行或取消后再提交"
            }));
        }
        if self.queue.items.iter().any(|item| {
            item.thread_id == tid
                && item.status == QueueStatus::Pending
                && (item.explicit_target().is_some() || item.kinds.migration)
        }) {
            return Ok(skipped_report(
                "该任务已有待执行的提供商/模型变更，请先等待完成或取消",
            ));
        }
        if self.queue.items.iter().any(|item| {
            item.thread_id == tid && item.status == QueueStatus::Pending && item.kinds.cwd
        }) {
            return Ok(skipped_report("请先完成或取消该任务的工作目录修复"));
        }
        if self.queue.items.iter().any(|item| {
            item.thread_id == tid && item.status == QueueStatus::Pending && item.requires_validation
        }) {
            return Ok(skipped_report(
                "该任务已有待副本验收的任务项，请先完成验收或取消后再提交",
            ));
        }
        // 与 `enqueue_image_slim` 一致：已有同任务普通待执行项时并入该项，不新增同 tid 双项。
        if let Some(existing) = self.queue.items.iter_mut().find(|item| {
            item.thread_id == tid
                && item.status == QueueStatus::Pending
                && item.explicit_target().is_none()
                && !item.kinds.migration
                && !item.kinds.cwd
                && !item.kinds.images
        }) {
            existing.kinds.images = true;
            self.queue.image_slim_selections.insert(
                tid,
                crate::image_slim::ImageSlimSelection {
                    source_fingerprint: resolved.source_fingerprint,
                    slim_image_ids: resolved.slim_image_ids,
                },
            );
            self.save();
            return Ok(ProviderChangeReport {
                enqueued: 1,
                skipped: Vec::new(),
            });
        }
        self.queue.items.push(QueueItem {
            thread_id: tid.clone(),
            title: resolved.title.clone(),
            project: resolved.project.clone(),
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: None,
            target_model: None,
            target_cwd: None,
            requires_validation: false,
            automatic: false,
            retry_after_ms: 0,
            kinds: RepairKinds {
                model: false,
                migration: false,
                cwd: false,
                roots: false,
                lineage: false,
                images: true,
            },
        });
        self.queue.image_slim_selections.insert(
            tid,
            crate::image_slim::ImageSlimSelection {
                source_fingerprint: resolved.source_fingerprint,
                slim_image_ids: resolved.slim_image_ids,
            },
        );
        self.save();
        Ok(ProviderChangeReport {
            enqueued: 1,
            skipped: Vec::new(),
        })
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
                cwd: false,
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
            if self.queue.items.iter().any(|item| {
                item.thread_id == task.thread_id
                    && item.status == QueueStatus::Pending
                    && item.kinds.cwd
            }) {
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
                    target_cwd: None,
                    requires_validation: false,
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

    /// 官方删除成功的任务同步取消对应待执行项（含待副本验收项，但不放行它们）。
    /// 失败 / 中止项保留 Pending；不触碰非 Pending 项、历史修复记录或剩余项的 `requires_validation`。
    pub fn cancel_succeeded_deletes(
        &mut self,
        outcomes: &[crate::appserver::BatchItemOutcome],
    ) -> usize {
        let done_ids: std::collections::HashSet<String> = outcomes
            .iter()
            .filter(|o| o.status == crate::appserver::BatchItemStatus::Done)
            .map(|o| crate::repair::parse_thread_id(&o.thread_id).to_ascii_lowercase())
            .collect();
        if done_ids.is_empty() {
            return 0;
        }
        let before = self.queue.items.len();
        self.queue.items.retain(|i| {
            !(i.status == QueueStatus::Pending
                && done_ids
                    .contains(&crate::repair::parse_thread_id(&i.thread_id).to_ascii_lowercase()))
        });
        before - self.queue.items.len()
    }

    /// 落盘前维持队列不变量：只留待执行项，已结算的（Done/Failed）移除。
    /// 结果在结算时已逐条写入修复历史（append_history），移除不丢信息。
    /// 批次结算回调：仅从共享队列移除与批次开始时快照一致的原项。
    /// 同 tid 新入队或已被用户修改的项与快照不相等，不会被误删。
    /// 同 tid 在原批次有多项时，回调只有 tid 无法区分具体哪一项：仅在当前队列恰好剩一个
    /// 精确等于某原项的项时才移除，否则保守不删，交由 `merge_batch_result` 按工作身份收尾。
    pub fn remove_batch_item(&mut self, original_items: &[QueueItem], thread_id: &str) -> bool {
        let orig_count = original_items
            .iter()
            .filter(|o| o.thread_id == thread_id)
            .count();
        if orig_count == 0 {
            return false;
        }
        let has_multiple_origs = orig_count > 1;
        let mut candidates = self
            .queue
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                original_items
                    .iter()
                    .any(|orig| orig.thread_id == thread_id && orig == *item)
            })
            .map(|(idx, _)| idx);
        let Some(first) = candidates.next() else {
            return false;
        };
        if has_multiple_origs && candidates.next().is_some() {
            return false;
        }
        // 同一内容重复入队也只移除回调对应的一项，避免连带删除其它相同项。
        self.queue.items.remove(first);
        true
    }

    /// 批次结束：以共享队列当前状态为基底做身份感知的增量合并（不全量替换）。
    /// - 与快照完全相等的原批次项：worker 仍保留 Pending 的采用 worker 结果（如 retry_after_ms），已结算的移除；
    /// - 用户新增、修改、取消后缺失或同 tid 重入队的项，以及队列级 target 元数据：保留当前共享队列的值。
    ///
    /// 原项与 worker 剩余 Pending 项按不可变工作身份一一消费配对，不按 tid 取第一个。
    pub fn merge_batch_result(
        &mut self,
        original_items: &[QueueItem],
        worker_queue: &AutoRepairQueue,
    ) {
        let worker_pending: Vec<&QueueItem> = worker_queue
            .items
            .iter()
            .filter(|w| w.status == QueueStatus::Pending)
            .collect();
        let mut worker_used = vec![false; worker_pending.len()];
        let mut mapping: Vec<Option<BatchOrigRemainder>> =
            (0..original_items.len()).map(|_| None).collect();

        // 第一遍：精确身份（kinds 完全相等）一一消费匹配，优先保证未收缩项稳定配对。
        for (oi, orig) in original_items.iter().enumerate() {
            let candidates: Vec<usize> = worker_pending
                .iter()
                .enumerate()
                .filter(|(wi, w)| !worker_used[*wi] && same_batch_item_exact(orig, w))
                .map(|(wi, _)| wi)
                .collect();
            if candidates.len() == 1 {
                let wi = candidates[0];
                worker_used[wi] = true;
                mapping[oi] = Some(BatchOrigRemainder::RemainingWorker(wi));
            }
        }

        // 第二遍：未精确匹配项按合法 kinds 子集匹配，仅接受互唯一 1:1 配对；无候选为已结算，歧义保守保留。
        let mut unmatched = Vec::new();
        let mut subset_cands: Vec<Vec<usize>> =
            (0..original_items.len()).map(|_| Vec::new()).collect();
        for (oi, orig) in original_items.iter().enumerate() {
            if mapping[oi].is_some() {
                continue;
            }
            unmatched.push(oi);
            subset_cands[oi] = worker_pending
                .iter()
                .enumerate()
                .filter(|(wi, w)| !worker_used[*wi] && same_batch_item_subset(orig, w))
                .map(|(wi, _)| wi)
                .collect();
        }
        for &oi in &unmatched {
            let cands = &subset_cands[oi];
            if cands.len() == 1 {
                let wi = cands[0];
                let mut takers = 0usize;
                for &other_oi in &unmatched {
                    if subset_cands[other_oi].contains(&wi) {
                        takers += 1;
                    }
                }
                if takers == 1 {
                    worker_used[wi] = true;
                    mapping[oi] = Some(BatchOrigRemainder::RemainingWorker(wi));
                }
            }
        }
        for &oi in &unmatched {
            if mapping[oi].is_none() {
                mapping[oi] = Some(if subset_cands[oi].is_empty() {
                    BatchOrigRemainder::Settled
                } else {
                    BatchOrigRemainder::KeepLive
                });
            }
        }

        let mut orig_used = vec![false; original_items.len()];
        let mut merged_items = Vec::with_capacity(self.queue.items.len());
        for cur in &self.queue.items {
            let orig_idx = original_items.iter().enumerate().position(|(oi, orig)| {
                !orig_used[oi] && orig.thread_id == cur.thread_id && orig == cur
            });
            match orig_idx {
                Some(oi) => {
                    orig_used[oi] = true;
                    match mapping[oi] {
                        Some(BatchOrigRemainder::RemainingWorker(wi)) => {
                            merged_items.push(worker_pending[wi].clone());
                        }
                        Some(BatchOrigRemainder::Settled) => {}
                        Some(BatchOrigRemainder::KeepLive) | None => merged_items.push(cur.clone()),
                    }
                }
                None => merged_items.push(cur.clone()),
            }
        }
        self.queue.items = merged_items;
        let mut merged_selections = worker_queue.image_slim_selections.clone();
        for (tid, sel) in &self.queue.image_slim_selections {
            merged_selections.insert(tid.clone(), sel.clone());
        }
        self.queue.image_slim_selections = merged_selections;
        prune_image_selections(&mut self.queue);
    }

    pub(super) fn prune_and_save(&mut self) {
        self.queue
            .items
            .retain(|i| i.status == QueueStatus::Pending);
        prune_image_selections(&mut self.queue);
        self.save();
    }

    /// 仅将过滤后的待执行队列克隆快照落盘：绝不修改当前内存队列的 Vec 长度或索引，
    /// 供按索引迭代的循环内 `RetryLater` 分支安全持久化重试状态。
    pub(super) fn save_pending_snapshot(&self) {
        let mut snapshot = self.clone();
        snapshot.prune_and_save();
    }
}
