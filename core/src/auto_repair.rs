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

fn prune_image_selections(queue: &mut AutoRepairQueue) {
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
            .filter(|i| {
                i.status == QueueStatus::Pending
                    && !i.requires_validation
                    && i.retry_after_ms <= now
            })
            .count()
    }
}

#[derive(Clone)]
pub struct AutoRepair {
    data_dir: PathBuf,
    pub queue: AutoRepairQueue,
    halcyon_models: Option<std::collections::HashSet<String>>,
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
    selection: Option<&crate::image_slim::ImageSlimSelection>,
) {
    let roots = crate::codex_paths::all_sessions_dirs(codex_home);
    let keep_recent = crate::config::DEFAULT_IMAGE_SLIM_KEEP_RECENT;
    let mut mutated = false;
    let slim_res = match selection {
        Some(sel) => {
            let ids: std::collections::BTreeSet<String> =
                sel.slim_image_ids.iter().cloned().collect();
            crate::repair::slim_thread_images_selected(
                thread_id,
                &roots,
                &ids,
                &sel.source_fingerprint,
            )
        }
        None => crate::repair::slim_thread_images(thread_id, &roots, keep_recent),
    };
    match slim_res {
        Ok(report) if report.slimmed == 0 => {
            details.push(format!("图片瘦身：扫描已无需瘦身{reason_suffix}"));
        }
        Ok(report) => {
            mutated = true;
            let saved_mb =
                report.bytes_before.saturating_sub(report.bytes_after) as f64 / 1024.0 / 1024.0;
            match selection {
                Some(_) => details.push(format!(
                    "图片瘦身（按选择）：替换 {} 张，回放体积缩小 {saved_mb:.1} MB{reason_suffix}",
                    report.slimmed
                )),
                None => details.push(format!(
                    "图片瘦身：替换 {} 张（保留最近 {keep_recent} 张），回放体积缩小 {saved_mb:.1} MB{reason_suffix}",
                    report.slimmed
                )),
            }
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
    } else if error.contains("cannot resume an unloaded multi-agent v2 sub-agent")
        || error.contains("direct app-server input is not allowed")
    {
        // Codex 对 multi-agent v2 子代理禁止单独恢复与直接投递 turn：保留原任务并如实记录原因。
        Some("Codex v2 子代理不支持独立恢复续跑，已保留原任务")
    } else if error.contains("no rollout found")
        || (error.contains("failed to resolve rollout path")
            && error.contains("file does not exist"))
    {
        Some("找不到任务历史文件")
    } else {
        None
    }
}

/// CWD 修复专属不可回退跳过原因：不复用“模型未切换/需要单独迁移”文案；
/// provider 冲突交由按任务 provider 的 spawn 修正或本地快路径，而不是误报跳过。
fn cwd_resume_skip_reason(message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("cannot resume an unloaded multi-agent v2 sub-agent")
        || lower.contains("direct app-server input is not allowed")
    {
        Some("Codex v2 子代理不支持独立恢复，已保留原任务")
    } else if lower.contains("no rollout found")
        || (lower.contains("failed to resolve rollout path")
            && lower.contains("file does not exist"))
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

/// 显式迁移 guard 配置一致性：起始指纹必须存在（进入时已可读）且当前内容哈希完全一致。
fn config_content_unchanged(path: &Path, initial: Option<[u8; 32]>) -> bool {
    initial
        .zip(crate::config::bounded_file_sha256(
            path,
            crate::config::MAX_CONFIG_FILE_BYTES,
        ))
        .is_some_and(|(before, now)| before == now)
}

struct CwdRepairRunner<'a> {
    codex_home: &'a Path,
    codex_exe: Option<&'a Path>,
    work_cwd: &'a Path,
    client: &'a mut Option<AppServerClient>,
    client_provider: &'a mut Option<String>,
    spawn_error: &'a mut Option<String>,
    active_child_pid: &'a std::sync::atomic::AtomicU32,
    batch_snapshot: &'a mut Option<crate::migration::BatchSnapshot>,
    snapshot_attempted: &'a mut bool,
}

impl CwdRepairRunner<'_> {
    fn fast_fallback(
        &mut self,
        reason_label: &str,
        thread_id: &str,
        target_cwd: &Path,
        still_allowed: &impl Fn() -> bool,
    ) -> ModelRepairStep {
        // 释放 app-server 对该任务持有的 writer 锁与文件句柄，避免快路径写入冲突。
        *self.client = None;
        if !*self.snapshot_attempted {
            *self.snapshot_attempted = true;
            match crate::migration::create_state_db_snapshot(self.codex_home, still_allowed) {
                Ok(snap) => *self.batch_snapshot = Some(snap),
                Err(e) => log::warn!("工作目录修复 state_5.sqlite 快照跳过: {e}"),
            }
        }
        match crate::migration::fast_repair_cwd(
            self.codex_home,
            thread_id,
            target_cwd,
            still_allowed,
            self.batch_snapshot.as_ref(),
        ) {
            Ok(crate::migration::FastRepairOutcome::Done(mut msgs)) => {
                let mut out = vec![format!(
                    "工作目录：app-server 路径不可用（{reason_label}），已回退本地快路径"
                )];
                out.append(&mut msgs);
                ModelRepairStep::Done(out)
            }
            Ok(crate::migration::FastRepairOutcome::Skipped(reason)) => {
                ModelRepairStep::Skipped(format!("工作目录：{reason}"))
            }
            Ok(crate::migration::FastRepairOutcome::Fallback(reason)) => {
                ModelRepairStep::Failed(format!(
                    "工作目录修复失败：app-server 路径（{reason_label}），快路径回退（{reason}）"
                ))
            }
            Err(_)
                if !still_allowed()
                    && !crate::migration::has_pending_migration(self.codex_home) =>
            {
                ModelRepairStep::Abort
            }
            Err(e) => ModelRepairStep::Failed(format!("工作目录快路径修复失败: {e}")),
        }
    }

    fn dispatch(
        &mut self,
        thread_id: &str,
        target_cwd: &Path,
        still_allowed: &impl Fn() -> bool,
    ) -> ModelRepairStep {
        let sessions_root = crate::codex_paths::sessions_dir(self.codex_home);
        let task_provider = crate::model_repair::thread_current_provider(&sessions_root, thread_id);
        // client 绑定到指定任务 provider：仅 provider 变化（或此前未成功持有 client）时重建。
        if self.client_provider.as_deref() != task_provider.as_deref() {
            *self.client = None;
            *self.spawn_error = None;
            *self.client_provider = task_provider.clone();
        }
        if self.client.is_none() && self.spawn_error.is_none() {
            let envs = [("CODEX_HOME".to_string(), clean_path_string(self.codex_home))];
            let spawned = self
                .codex_exe
                .ok_or_else(|| "找不到 Codex app-server".to_owned())
                .and_then(|exe| match task_provider.as_deref() {
                    Some(tp) => AppServerClient::spawn_for_provider(exe, self.work_cwd, &envs, tp),
                    None => AppServerClient::spawn_with_env(exe, self.work_cwd, &envs),
                });
            match spawned {
                Ok(c) => {
                    self.active_child_pid
                        .store(c.pid(), std::sync::atomic::Ordering::Release);
                    *self.client = Some(c);
                }
                Err(e) => *self.spawn_error = Some(e),
            }
        }
        let resume_result = match self.client.as_mut() {
            Some(c) => {
                c.resume_with_overrides(thread_id, None, None, Some(&target_cwd.to_string_lossy()))
            }
            None => Err(self
                .spawn_error
                .clone()
                .unwrap_or_else(|| "找不到 Codex app-server".to_owned())),
        };
        match resume_result {
            Ok(()) => {
                let expected = target_cwd
                    .canonicalize()
                    .unwrap_or_else(|_| target_cwd.to_path_buf());
                match crate::model_repair::thread_cwd(&sessions_root, thread_id) {
                    Some(actual)
                        if actual.canonicalize().unwrap_or_else(|_| actual.clone()) == expected =>
                    {
                        ModelRepairStep::Done(vec![format!(
                            "工作目录：已更新为 {}（路径：app-server）",
                            target_cwd.display()
                        )])
                    }
                    _ => self.fast_fallback(
                        "app-server 返回后索引 cwd 未生效",
                        thread_id,
                        target_cwd,
                        still_allowed,
                    ),
                }
            }
            Err(e) if e.contains("already has an active writer") => ModelRepairStep::RetryLater,
            Err(e) if cwd_resume_skip_reason(&e).is_some() => ModelRepairStep::Skipped(format!(
                "工作目录：{}",
                cwd_resume_skip_reason(&e).unwrap_or_default()
            )),
            Err(e) => self.fast_fallback(&e, thread_id, target_cwd, still_allowed),
        }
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

    fn has_pending_non_explicit_migration(&self) -> bool {
        self.queue.items.iter().any(|item| {
            item.status == QueueStatus::Pending
                && !item.requires_validation
                && item.explicit_target().is_none()
                && item.kinds.migration
        })
    }

    fn clear_pending_model_and_migration(&mut self) -> usize {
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
    pub fn remove_batch_item(&mut self, original_items: &[QueueItem], thread_id: &str) -> bool {
        let Some(orig) = original_items.iter().find(|o| o.thread_id == thread_id) else {
            return false;
        };
        let before = self.queue.items.len();
        self.queue.items.retain(|item| item != orig);
        self.queue.items.len() != before
    }

    /// 批次结束：以共享队列当前状态为基底做身份感知的增量合并（不全量替换）。
    /// - 与快照完全相等的原批次项：worker 仍保留 Pending 的采用 worker 结果（如 retry_after_ms），已结算的移除；
    /// - 用户新增、修改、取消后缺失或同 tid 重入队的项，以及队列级 target 元数据：保留当前共享队列的值。
    pub fn merge_batch_result(
        &mut self,
        original_items: &[QueueItem],
        worker_queue: &AutoRepairQueue,
    ) {
        let mut merged_items = Vec::with_capacity(self.queue.items.len());
        for cur in &self.queue.items {
            let unchanged_orig = original_items
                .iter()
                .find(|orig| orig.thread_id == cur.thread_id && *orig == cur);
            match unchanged_orig {
                Some(orig) => {
                    if let Some(rem) = worker_queue
                        .items
                        .iter()
                        .find(|w| w.status == QueueStatus::Pending && w.thread_id == orig.thread_id)
                    {
                        merged_items.push(rem.clone());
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

    fn prune_and_save(&mut self) {
        self.queue
            .items
            .retain(|i| i.status == QueueStatus::Pending);
        prune_image_selections(&mut self.queue);
        self.save();
    }

    /// 仅在桌面已退出时逐项执行。等待重试的项不写入已结算记录。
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
        if self.has_pending_non_explicit_migration()
            && !crate::config::is_provider_model_compatible(
                &self.queue.target_provider,
                &self.queue.target_model,
            )
        {
            let provider = self.queue.target_provider.clone();
            let model = self.queue.target_model.clone();
            self.queue.retry_after_ms = 0;
            self.queue.items.retain_mut(|item| {
                if item.status == QueueStatus::Pending
                    && !item.requires_validation
                    && item.explicit_target().is_none()
                    && item.kinds.migration
                {
                    item.kinds.migration = false;
                    item.migration_from = None;
                    item.retry_after_ms = 0;
                }
                !item.kinds.is_empty()
            });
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
        let current_ownership: std::collections::HashMap<String, (Option<String>, Option<String>)> =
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
        let mut client: Option<AppServerClient> = None;
        let mut cwd_client_provider: Option<String> = None;
        let active_child_pid = std::sync::atomic::AtomicU32::new(0);
        let mut spawn_error = None;
        let mut batch_snapshot: Option<crate::migration::BatchSnapshot> = None;
        let mut snapshot_attempted = false;
        self.queue.items.sort_by_key(|i| !i.kinds.migration);
        let model_info_cache = crate::rewrite::ModelInfoCache::new(codex_home.to_path_buf());
        let model_registry_info = model_info_cache.get();
        let model_registry = crate::model_repair::load_provider_registry_status(
            codex_home,
            model_registry_info.as_ref(),
            self.halcyon_models.as_ref(),
        );
        // 同 provider 模型修复复用 app-server：仅 provider 变化或进入非纯模型分支时释放重建。
        let mut model_client: Option<AppServerClient> = None;
        let mut model_client_tag: Option<String> = None;
        let mut model_spawn_error: Option<String> = None;
        for i in 0..self.queue.items.len() {
            if self.queue.items[i].status != QueueStatus::Pending
                || self.queue.items[i].retry_after_ms > batch_time
                || self.queue.items[i].requires_validation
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
            let pure_model_item = kinds.model
                && !kinds.migration
                && !kinds.cwd
                && !kinds.roots
                && !kinds.lineage
                && !kinds.images;
            if !pure_model_item {
                if model_client.is_some() {
                    model_client = None;
                    active_child_pid.store(0, std::sync::atomic::Ordering::Release);
                }
                model_client_tag = None;
                model_spawn_error = None;
            }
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
                    // 进入事务前一次性确认目标已登记并记录 config.toml 内容指纹；guard 内只做轻量内容哈希
                    // 校验（配置变更或不可读即 fail-closed 中止），避免每次 guard 重解析 TOML。
                    let (_, _, reg_list) = crate::migration::list_registered_providers(codex_home);
                    let explicit_registered = reg_list.iter().any(|p| p.id == tp);
                    let cfg_path = codex_home.join("config.toml");
                    let cfg_hash = crate::config::bounded_file_sha256(
                        &cfg_path,
                        crate::config::MAX_CONFIG_FILE_BYTES,
                    );
                    let guard = || {
                        if is_external_codex_running(&active_child_pid, &running)
                            || !crate::config::is_provider_model_compatible(&tp, &tm)
                        {
                            return false;
                        }
                        explicit_registered && config_content_unchanged(&cfg_path, cfg_hash)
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
                            && model_info_cache.get().is_some_and(|info| {
                                self.queue.matches_target(&info)
                                    && crate::config::is_provider_model_compatible(
                                        &info.default_provider,
                                        &info.default_model,
                                    )
                            })
                    };
                    match (source, model_info_cache.get()) {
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
            let mut skipped = false;
            if kinds.cwd && errors.is_empty() {
                let target = self.queue.items[i].target_cwd.clone().unwrap_or_default();
                if target.trim().is_empty() {
                    errors.push("工作目录修复缺少目标目录".to_string());
                }
                let target_path = PathBuf::from(&target);
                if target.trim().is_empty() {
                    // 错误已在上方记录。
                } else if !target_path.is_dir() {
                    errors.push("目标工作目录已失效，请重新选择".to_string());
                } else {
                    let fast_guard = || {
                        !is_external_codex_running(&active_child_pid, &running)
                            && target_path.is_dir()
                    };
                    let mut runner = CwdRepairRunner {
                        codex_home,
                        codex_exe,
                        work_cwd,
                        client: &mut client,
                        client_provider: &mut cwd_client_provider,
                        spawn_error: &mut spawn_error,
                        active_child_pid: &active_child_pid,
                        batch_snapshot: &mut batch_snapshot,
                        snapshot_attempted: &mut snapshot_attempted,
                    };
                    let step = runner.dispatch(&thread_id, &target_path, &fast_guard);
                    match step {
                        ModelRepairStep::Done(msgs) => details.extend(msgs),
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
                    self.queue.image_slim_selections.get(&thread_id),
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
            if kinds.model && !kinds.migration && errors.is_empty() {
                let (requested_provider, target, is_explicit) =
                    resolve_effective_model_target(&self.queue.items[i], &self.queue);
                let target_info_opt: Option<ModelInfo> = if is_explicit
                    && !crate::config::is_provider_model_compatible(&requested_provider, &target)
                {
                    errors.push(format!(
                        "目标模型 {target} 与目标提供商 {requested_provider} 不兼容"
                    ));
                    None
                } else {
                    match crate::model_repair::thread_current_provider(&sessions, &thread_id) {
                        None => {
                            skipped = true;
                            details.push("模型：无法确认任务当前提供商，未切换模型".into());
                            None
                        }
                        Some(tp)
                            if crate::model_repair::thread_provider_mismatch(
                                &sessions, &thread_id, &tp,
                            )
                            .is_some() =>
                        {
                            skipped = true;
                            details.push("模型：任务提供商索引与权威记录不一致，未切换模型".into());
                            None
                        }
                        Some(tp) => {
                            if is_explicit && requested_provider != tp {
                                skipped = true;
                                details.push(
                                    "模型：目标提供商与任务当前提供商不同，需通过更改提供商迁移。未切换模型"
                                        .into(),
                                );
                                None
                            } else if !crate::config::is_provider_model_compatible(&tp, &target) {
                                skipped = true;
                                details.push(
                                    "模型：目标模型与任务当前提供商不兼容，未切换模型".into(),
                                );
                                None
                            } else if is_explicit {
                                Some(ModelInfo {
                                    default_provider: tp.clone(),
                                    default_model: target.clone(),
                                    available_models: [target.clone()].into_iter().collect(),
                                })
                            } else {
                                if crate::model_repair::is_model_available_for_task_provider(
                                    &target,
                                    &tp,
                                    &model_registry,
                                ) {
                                    Some(ModelInfo {
                                        default_provider: tp.clone(),
                                        default_model: target.clone(),
                                        available_models: [target.clone()].into_iter().collect(),
                                    })
                                } else {
                                    skipped = true;
                                    details.push(
                                        "模型：目标模型不在任务当前提供商的可用目录中，未切换模型"
                                            .into(),
                                    );
                                    None
                                }
                            }
                        }
                    }
                };
                if let Some(target_info) = target_info_opt {
                    let task_provider = target_info.default_provider.clone();
                    let target_still_allowed = || {
                        crate::config::is_provider_model_compatible(&task_provider, &target)
                            && (is_explicit
                                || crate::model_repair::is_model_available_for_task_provider(
                                    &target,
                                    &task_provider,
                                    &model_registry,
                                ))
                    };
                    // 连续同 provider 模型项复用 model_client；先关闭 cwd 遗留 client，保证同一时刻最多一个代理子进程。
                    client = None;
                    if model_client_tag.as_deref() != Some(task_provider.as_str()) {
                        model_client = None;
                        model_spawn_error = None;
                        model_client_tag = Some(task_provider.clone());
                    }
                    if model_client.is_none() && model_spawn_error.is_none() {
                        match codex_exe
                            .ok_or_else(|| "找不到 Codex app-server".to_owned())
                            .and_then(|exe| {
                                AppServerClient::spawn_for_provider(
                                    exe,
                                    work_cwd,
                                    &[("CODEX_HOME".to_string(), clean_path_string(codex_home))],
                                    &task_provider,
                                )
                            }) {
                            Ok(c) => {
                                active_child_pid
                                    .store(c.pid(), std::sync::atomic::Ordering::Release);
                                model_client = Some(c);
                            }
                            Err(e) => model_spawn_error = Some(e),
                        }
                    }
                    if is_external_codex_running(&active_child_pid, &running) {
                        self.prune_and_save();
                        return make_summary(&self.queue, counts, items, true);
                    }
                    if !target_still_allowed() {
                        skipped = true;
                        details.push(
                            "模型：目标模型已不在任务当前提供商的可用目录中，未切换模型".into(),
                        );
                    } else {
                        let fast_guard = || {
                            !is_external_codex_running(&active_child_pid, &running)
                                && target_still_allowed()
                        };
                        let step = dispatch_same_provider_model_repair(
                            &target,
                            || {
                                if let Some(c) = model_client.as_mut() {
                                    let started = std::time::Instant::now();
                                    // 进程已通过 -c 固定任务 provider，同时传 Some(task_provider) 让
                                    // resume_with_overrides 复核官方返回的 modelProvider 未被改变。
                                    let res = c.resume_with_overrides(
                                        &thread_id,
                                        Some(&target),
                                        Some(&task_provider),
                                        None,
                                    );
                                    log::info!(
                                        "thread/resume elapsed_ms={}",
                                        started.elapsed().as_millis()
                                    );
                                    Ok(res)
                                } else {
                                    Err(model_spawn_error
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

            if !errors.is_empty() {
                log::warn!(
                    "修复项失败 thread_id={} reason={}",
                    thread_id,
                    crate::server::redact_secret_like_tokens(&errors.join("；"))
                );
            } else if skipped {
                log::info!(
                    "修复项跳过 thread_id={} reason={}",
                    thread_id,
                    details
                        .first()
                        .map(|d| crate::server::redact_secret_like_tokens(d))
                        .unwrap_or_else(|| "skipped".to_string())
                );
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
            let current_owner = current_ownership.get(&thread_id);
            let display_project = current_owner.map(|m| m.0.clone()).unwrap_or_else(|| {
                display
                    .projects
                    .get(&thread_id)
                    .cloned()
                    .or_else(|| self.queue.items[i].project.clone())
            });
            let display_project_source = current_owner.and_then(|m| m.1.clone());
            let elapsed_ms = started_item.elapsed().as_millis() as u64;
            let batch_details = details.iter().map(|d| sanitize_batch_detail(d)).collect();
            self.append_history(&RepairRecord {
                thread_id: thread_id.clone(),
                title: display_title.clone(),
                project: display_project.clone(),
                project_source: display_project_source,
                target_cwd: self.queue.items[i].target_cwd.clone(),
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

fn clean_path_string(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
    }
    #[cfg(not(windows))]
    {
        raw.into_owned()
    }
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
    fn cwd_runner_falls_back_to_fast_path_when_app_server_missing() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex-home");
        let sessions = home.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let tid = uuid::Uuid::new_v4().to_string();
        let shard = sessions.join(format!("rollout-{tid}.jsonl"));
        let target_dir = dir.path().join("new-cwd");
        std::fs::create_dir_all(&target_dir).unwrap();
        let old_cwd = dir.path().join("gone-cwd");
        let settings = serde_json::json!({
            "model":"m1", "model_provider_id":"openai", "cwd":old_cwd,
            "approval_policy":"never", "approvals_reviewer":"user",
            "permission_profile":{"type":"disabled"},
            "collaboration_mode":{"mode":"default","settings":{"model":"m1"}}
        });
        let body = format!(
            "{}\n{}\n",
            serde_json::json!({"type":"session_meta","ordinal":1,"timestamp":"2026-01-01T00:00:00Z","payload":{"id":tid,"model_provider":"openai","cwd":old_cwd}}),
            serde_json::json!({"type":"event_msg","ordinal":2,"timestamp":"2026-01-01T00:00:01Z","payload":{"type":"thread_settings_applied","thread_id":tid,"thread_settings":settings}})
        );
        std::fs::write(&shard, body.as_bytes()).unwrap();
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, model_provider TEXT,
                model TEXT, cwd TEXT, reasoning_effort TEXT, project_id TEXT, thread_source TEXT, archived INTEGER);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, 'openai', 'm1', ?3, 'low', NULL, 'user', 0)",
            rusqlite::params![tid, shard.to_str().unwrap(), old_cwd.to_str().unwrap()],
        )
        .unwrap();
        drop(db);

        let pid = std::sync::atomic::AtomicU32::new(0);
        let mut client = None;
        let mut client_provider = None;
        let mut spawn_error = None;
        let mut batch_snapshot = None;
        let mut snapshot_attempted = false;
        let mut runner = CwdRepairRunner {
            codex_home: &home,
            codex_exe: None,
            work_cwd: dir.path(),
            client: &mut client,
            client_provider: &mut client_provider,
            spawn_error: &mut spawn_error,
            active_child_pid: &pid,
            batch_snapshot: &mut batch_snapshot,
            snapshot_attempted: &mut snapshot_attempted,
        };
        let step = runner.dispatch(&tid, &target_dir, &|| true);
        assert!(
            matches!(step, ModelRepairStep::Done(_)),
            "app-server 不可用时必须回退快路径"
        );
        let content = String::from_utf8(std::fs::read(&shard).unwrap()).unwrap();
        assert!(content.starts_with(&body), "历史前缀逐字节不变");
        assert_eq!(
            crate::model_repair::thread_cwd(&sessions, &tid).as_deref(),
            Some(target_dir.as_path())
        );

        // 目标目录不存在时拒绝修改且文件不变。
        let before_bad = std::fs::read(&shard).unwrap();
        let step_bad = runner.dispatch(&tid, &dir.path().join("missing-target"), &|| true);
        assert!(matches!(
            step_bad,
            ModelRepairStep::Failed(_) | ModelRepairStep::Skipped(_)
        ));
        assert_eq!(std::fs::read(&shard).unwrap(), before_bad);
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
            project_source: None,
            parent_thread_id: None,
            cwd_exists: None,
            model_mismatch: None,
            provider_mismatch: None,
            provider_issue_kind: None,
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
    fn v2_subagent_non_resumable_rejection_skips_and_preserves_original() {
        for msg in [
            "cannot resume an unloaded multi-agent v2 sub-agent through its parent; resume the parent first",
            "direct app-server input is not allowed for multi-agent v2 sub-agents",
        ] {
            assert!(resume_skip_reason(msg).is_some(), "必须识别不可续跑原因: {msg}");
            let mut fast_called = false;
            let step = dispatch_same_provider_model_repair(
                "target-model",
                || Ok(Err(msg.to_string())),
                || {
                    fast_called = true;
                    Ok(crate::migration::FastRepairOutcome::Done(vec!["fast".into()]))
                },
                || true,
                || false,
            );
            assert!(!fast_called, "遇到 Codex v2 不可续跑拒绝时不得快路径写入原任务");
            assert!(
                matches!(step, ModelRepairStep::Skipped(ref reason) if reason.contains("Codex v2 子代理不支持独立恢复续跑") && reason.contains("已保留原任务")),
                "必须跳过并给出不可续跑原因，实际：{step:?}"
            );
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
        assert!(!ar.has_pending_non_explicit_migration());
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
                target_cwd: None,
                requires_validation: false,
                automatic: false,
                retry_after_ms: 0,
                kinds: RepairKinds::model_only(),
            }],
            image_slim_selections: Default::default(),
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
                target_cwd: None,
                requires_validation: false,
                automatic: false,
                retry_after_ms: 0,
                kinds: RepairKinds {
                    model: false,
                    migration: false,
                    cwd: false,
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
                target_cwd: None,
                requires_validation: false,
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
            target_cwd: None,
            requires_validation: false,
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
            target_cwd: None,
            requires_validation: false,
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
                project_source: None,
                parent_thread_id: None,
                cwd_exists: None,
                model_mismatch: Some("hcy-demo/m1".to_string()),
                provider_mismatch: Some("halcyon".to_string()),
                provider_issue_kind: None,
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
            target_cwd: None,
            requires_validation: false,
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
        assert!(ar.queue.items.iter().any(|i| i.thread_id == id_ok
            && i.kinds.images
            && !i.kinds.model
            && !i.kinds.migration));
        assert!(ar.queue.items.iter().any(|i| i.thread_id == id_explicit
            && !i.kinds.images
            && i.explicit_target().is_some()));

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
        run_image_slim_pipeline(home, tid, true, &mut details, &mut errors, "", None);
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
        run_image_slim_pipeline(home, tid, true, &mut details, &mut errors, "", None);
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

    struct ModelProviderFixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        data_dir: PathBuf,
        work: PathBuf,
        tid: String,
        shard: PathBuf,
    }

    fn setup_model_provider_fixture(
        global_provider: &str,
        global_model: &str,
        catalog_slugs: &[&str],
        task_provider: &str,
        task_model: &str,
    ) -> ModelProviderFixture {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex");
        let data_dir = dir.path().join("data");
        let work = dir.path().join("ws");
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let catalog: Vec<serde_json::Value> = catalog_slugs
            .iter()
            .map(|s| serde_json::json!({ "slug": s }))
            .collect();
        std::fs::write(
            home.join("catalog.json"),
            serde_json::json!({ "models": catalog }).to_string(),
        )
        .unwrap();
        let hcy_catalog: Vec<serde_json::Value> = catalog_slugs
            .iter()
            .filter(|s| s.starts_with("hcy-"))
            .map(|s| serde_json::json!({ "slug": s }))
            .collect();
        std::fs::write(
            home.join(crate::codex_integration::HALCYON_CATALOG_FILENAME),
            serde_json::json!({ "models": hcy_catalog }).to_string(),
        )
        .unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "model_provider = \"{global_provider}\"\nmodel = \"{global_model}\"\nmodel_catalog_json = \"catalog.json\"\nmodel_reasoning_effort = \"low\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n"
            ),
        )
        .unwrap();
        let tid = uuid::Uuid::new_v4().to_string();
        let shard = home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        let settings = serde_json::json!({
            "model": task_model, "model_provider_id": task_provider, "cwd": work,
            "reasoning_effort": "low",
            "approval_policy": "never", "approvals_reviewer": "user",
            "permission_profile": {"type": "disabled"},
            "collaboration_mode": {"mode": "default", "settings": {"model": task_model, "reasoning_effort": "low"}}
        });
        let lines = [
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
                "payload": {"id": tid, "session_id": tid, "model_provider": task_provider, "cwd": work, "timestamp": "2026-01-01T00:00:00Z", "source": "vscode", "thread_source": "user"}
            }),
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:02Z", "ordinal": 2, "type": "event_msg",
                "payload": {"type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings}
            }),
        ];
        let body: String = lines
            .iter()
            .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
            .collect();
        std::fs::write(&shard, body).unwrap();
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY, title TEXT, name TEXT, project_id TEXT, cwd TEXT,
                model_provider TEXT, model TEXT, reasoning_effort TEXT, thread_source TEXT,
                archived INTEGER, created_at INTEGER, updated_at INTEGER, rollout_path TEXT,
                source TEXT, attached_thread_parent_id TEXT
            );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads (id, title, cwd, model_provider, model, reasoning_effort, thread_source, archived, created_at, updated_at, rollout_path, source) VALUES (?1, 't', ?2, ?3, ?4, 'low', 'user', 0, 1, 2, ?5, 'vscode')",
            rusqlite::params![
                tid,
                work.to_string_lossy().as_ref(),
                task_provider,
                task_model,
                shard.to_string_lossy().as_ref()
            ],
        )
        .unwrap();
        drop(db);
        ModelProviderFixture {
            _dir: dir,
            home,
            data_dir,
            work,
            tid,
            shard,
        }
    }

    fn fixture_db_model(f: &ModelProviderFixture) -> (String, String) {
        let db = rusqlite::Connection::open(f.home.join("state_5.sqlite")).unwrap();
        db.query_row(
            "SELECT model_provider, model FROM threads WHERE id = ?1",
            [&f.tid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    fn queue_model_item(ar: &mut AutoRepair, tid: &str, explicit: Option<(&str, &str)>) {
        ar.queue.items.push(QueueItem {
            thread_id: tid.to_string(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: explicit.map(|(p, _)| p.to_string()),
            target_model: explicit.map(|(_, m)| m.to_string()),
            target_cwd: None,
            requires_validation: false,
            automatic: false,
            retry_after_ms: 0,
            kinds: RepairKinds::model_only(),
        });
    }

    #[test]
    fn non_explicit_model_repair_uses_task_provider_not_global_openai_provider() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let mut ar = AutoRepair::load(&f.data_dir);
        ar.queue.target_provider = "openai".to_string();
        ar.queue.target_model = "hcy-kimi/k3.2-flash".to_string();
        queue_model_item(&mut ar, &f.tid, None);
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(summary.done, 1, "summary={summary:?}");
        assert_eq!(summary.failed, 0, "summary={summary:?}");
        assert_eq!(
            fixture_db_model(&f),
            ("halcyon".to_string(), "hcy-kimi/k3.2-flash".to_string())
        );
        let authority =
            crate::model_repair::read_thread_authority(&f.shard, &f.tid).expect("authority");
        assert_eq!(authority.provider.as_deref(), Some("halcyon"));
        assert_eq!(authority.model.as_deref(), Some("hcy-kimi/k3.2-flash"));
        assert!(!crate::migration::has_pending_migration(&f.home));
    }

    #[test]
    fn non_explicit_model_repair_not_aborted_by_global_provider_model_mismatch() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "hcy-kimi2/k3.1-pro-highspeed",
            &[
                "hcy-kimi/k3.2-flash",
                "hcy-kimi2/k3.1-pro-highspeed",
                "gpt-5",
            ],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let mut ar = AutoRepair::load(&f.data_dir);
        ar.queue.target_provider = "halcyon".to_string();
        ar.queue.target_model = "hcy-kimi/k3.2-flash".to_string();
        queue_model_item(&mut ar, &f.tid, None);
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert!(!summary.paused, "不应中止非显式模型队列: {summary:?}");
        assert_eq!(summary.done, 1, "summary={summary:?}");
        assert_eq!(
            fixture_db_model(&f),
            ("halcyon".to_string(), "hcy-kimi/k3.2-flash".to_string())
        );
    }

    #[test]
    fn explicit_same_provider_model_repair_keeps_halcyon_under_both_global_configs() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (gp, gm) in [
            ("openai", "gpt-5"),
            ("openai", "hcy-kimi2/k3.1-pro-highspeed"),
        ] {
            let f = setup_model_provider_fixture(
                gp,
                gm,
                &["hcy-kimi/k3.2-flash", "gpt-5"],
                "halcyon",
                "hcy-kimi2/k3.2-flash",
            );
            let prefix = std::fs::read(&f.shard).unwrap();
            let mut ar = AutoRepair::load(&f.data_dir);
            queue_model_item(&mut ar, &f.tid, Some(("halcyon", "hcy-kimi/k3.2-flash")));
            let summary = ar.execute_with_probe_summary(
                None,
                &f.work,
                &f.home,
                &mut |_, _, _, _, _| {},
                |_| false,
            );
            assert_eq!(summary.done, 1, "gp={gp} gm={gm} summary={summary:?}");
            assert_eq!(
                fixture_db_model(&f),
                ("halcyon".to_string(), "hcy-kimi/k3.2-flash".to_string())
            );
            let after = std::fs::read(&f.shard).unwrap();
            assert!(after.starts_with(&prefix), "原始前缀必须逐字节保留");
            assert!(!crate::migration::has_pending_migration(&f.home));
        }
    }

    #[test]
    fn model_only_explicit_cross_provider_does_not_change_provider() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let before = std::fs::read(&f.shard).unwrap();
        let mut ar = AutoRepair::load(&f.data_dir);
        queue_model_item(&mut ar, &f.tid, Some(("openai", "gpt-5")));
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(summary.done, 0);
        assert_eq!(summary.failed, 0);
        assert_eq!(
            summary.skipped, 1,
            "跨 provider 的 model-only 项必须跳过: {summary:?}"
        );
        assert_eq!(
            fixture_db_model(&f),
            ("halcyon".to_string(), "hcy-kimi2/k3.2-flash".to_string())
        );
        assert_eq!(std::fs::read(&f.shard).unwrap(), before);
    }

    #[test]
    fn model_only_explicit_incompatible_target_fails_closed() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let before = std::fs::read(&f.shard).unwrap();
        let mut ar = AutoRepair::load(&f.data_dir);
        queue_model_item(&mut ar, &f.tid, Some(("openai", "hcy-kimi/k3.2-flash")));
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(
            summary.failed, 1,
            "显式 provider/model 不兼容必须失败: {summary:?}"
        );
        assert_eq!(
            fixture_db_model(&f),
            ("halcyon".to_string(), "hcy-kimi2/k3.2-flash".to_string())
        );
        assert_eq!(std::fs::read(&f.shard).unwrap(), before);
    }

    #[test]
    fn real_cross_provider_migration_still_switches_to_openai() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let mut ar = AutoRepair::load(&f.data_dir);
        ar.queue.items.push(QueueItem {
            thread_id: f.tid.clone(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: Some("halcyon".to_string()),
            target_provider: Some("openai".to_string()),
            target_model: Some("gpt-5".to_string()),
            target_cwd: None,
            requires_validation: false,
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
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(summary.done, 1, "真正跨 provider 迁移应成功: {summary:?}");
        assert_eq!(
            fixture_db_model(&f),
            ("openai".to_string(), "gpt-5".to_string())
        );
        assert!(!crate::migration::has_pending_migration(&f.home));
    }

    #[test]
    fn is_model_available_for_task_provider_uses_shared_provider_registry() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"hcy-kimi2/legacy\"\nmodel_catalog_json = \"catalog.json\"\n",
        )
        .unwrap();
        std::fs::write(
            home.join("catalog.json"),
            r#"{"models":[{"slug":"hcy-kimi/k3.2-flash"},{"slug":"gpt-5"}]}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(crate::codex_integration::HALCYON_CATALOG_FILENAME),
            r#"{"models":[{"slug":"hcy-kimi/k3.2-flash"}]}"#,
        )
        .unwrap();
        std::fs::write(
            home.join("models_cache.json"),
            r#"{"models":[{"slug":"hcy-cached/m1"},{"slug":"gpt-5-codex"}]}"#,
        )
        .unwrap();

        let info = ModelInfo::load(home).unwrap();
        let reg = crate::model_repair::load_provider_registry_status(home, Some(&info), None);
        let ok = |m: &str, p: &str| {
            crate::model_repair::is_model_available_for_task_provider(m, p, &reg)
        };
        assert!(ok("hcy-kimi/k3.2-flash", "halcyon"));
        assert!(!ok("gpt-5", "halcyon"), "halcyon 下非 hcy 模型前缀不兼容");
        assert!(
            !ok("hcy-kimi2/legacy", "halcyon"),
            "不兼容全局默认模型不污染 halcyon 目录"
        );
        assert!(ok("gpt-5", "openai"));
        assert!(!ok("hcy-kimi/k3.2-flash", "openai"));

        let live: std::collections::HashSet<String> =
            ["hcy-kimi/k3.2-flash".to_string()].into_iter().collect();
        let reg_live =
            crate::model_repair::load_provider_registry_status(home, Some(&info), Some(&live));
        assert!(
            !crate::model_repair::is_model_available_for_task_provider(
                "hcy-kimi2/legacy",
                "halcyon",
                &reg_live
            ),
            "live 路由覆盖后不再使用缓存残留"
        );
    }

    #[test]
    fn non_explicit_stale_target_model_skips_item_without_touching_task_or_batch() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "halcyon",
            "hcy-kimi2/k3.2-flash",
            &["hcy-kimi/k3.2-flash"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let before = std::fs::read(&f.shard).unwrap();
        let mut ar = AutoRepair::load(&f.data_dir);
        ar.queue.target_provider = "halcyon".to_string();
        ar.queue.target_model = "hcy-kimi2/k3.2-flash".to_string();
        queue_model_item(&mut ar, &f.tid, None);
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert!(!summary.paused);
        assert_eq!(summary.done, 0);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.skipped, 1, "陈旧目标模型必须单项跳过: {summary:?}");
        assert_eq!(
            fixture_db_model(&f),
            ("halcyon".to_string(), "hcy-kimi2/k3.2-flash".to_string())
        );
        assert_eq!(std::fs::read(&f.shard).unwrap(), before);
    }

    #[test]
    #[ignore = "显式运行：需要本机捆绑 codex.exe app-server（隔离临时 CODEX_HOME，不访问真实上游）"]
    fn real_appserver_same_provider_model_repair_keeps_halcyon_with_global_openai_mismatch() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex as StdMutex};

        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(codex_exe) = crate::appserver::default_install_root()
            .and_then(|root| crate::appserver::find_codex_exe(&root))
        else {
            eprintln!("未找到本机捆绑 codex.exe，跳过真实 app-server 合成验收");
            return;
        };
        const DISABLE_ARGS: &[&str] = &[
            "--disable",
            "plugins",
            "--disable",
            "plugin_discovery_prefetch",
            "--disable",
            "remote_plugin",
            "--disable",
            "apps",
            "--disable",
            "tool_suggest",
        ];

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let req_lines = Arc::new(StdMutex::new(Vec::<String>::new()));
        let req_bg = req_lines.clone();
        let server_thread = std::thread::spawn(move || {
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let mut stream = stream;
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        let mut content_len = 0usize;
                        let mut first = true;
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                            if first {
                                req_bg.lock().unwrap().push(line.trim().to_string());
                                first = false;
                            }
                            if let Some(v) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        if content_len > 0 {
                            let mut buf = vec![0u8; content_len];
                            let _ = std::io::Read::read_exact(&mut reader, &mut buf);
                        }
                        let body = r#"{"object":"list","data":[{"id":"hcy-kimi/k3.2-flash","object":"model","created":1,"owned_by":"halcyon"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("codex-home");
        let work = tmp.path().join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let home_str = clean_path_string(&home);
        {
            let init_client = AppServerClient::spawn_with_args(
                &codex_exe,
                &work,
                &[
                    ("CODEX_HOME".to_string(), home_str.clone()),
                    ("HOME".to_string(), home_str.clone()),
                    (
                        "OPENAI_API_KEY".to_string(),
                        "sk-loopback-dummy".to_string(),
                    ),
                ],
                DISABLE_ARGS,
            )
            .expect("启动隔离 app-server 初始化 schema 失败");
            drop(init_client);
        }
        assert!(home.join("state_5.sqlite").is_file());

        let make_task = |model: &str| -> String {
            let tid = uuid::Uuid::new_v4().to_string();
            let shard = home
                .join("sessions")
                .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
            std::fs::create_dir_all(shard.parent().unwrap()).unwrap();
            let settings = serde_json::json!({
                "model": model, "model_provider_id": "halcyon", "cwd": work,
                "reasoning_effort": "low",
                "approval_policy": "never", "approvals_reviewer": "user",
                "permission_profile": {"type": "disabled"},
                "collaboration_mode": {"mode": "default", "settings": {"model": model, "reasoning_effort": "low"}}
            });
            let lines = [
                serde_json::json!({
                    "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
                    "payload": {
                        "id": tid, "session_id": tid, "model_provider": "halcyon", "cwd": work,
                        "timestamp": "2026-01-01T00:00:00Z",
                        "runtime_workspace_roots": [work],
                        "originator": "Codex Desktop", "cli_version": "0.179.0",
                        "source": "vscode", "thread_source": "user", "history_mode": "paginated",
                        "base_instructions": {
                            "text": "You are Codex.",
                            "provenance": { "type": "model", "model": model }
                        }
                    }
                }),
                serde_json::json!({
                    "timestamp": "2026-01-01T00:00:01Z", "ordinal": 2, "type": "response_item",
                    "payload": { "type": "message", "role": "user",
                        "content": [{ "type": "input_text", "text": "synthetic fixture" }] }
                }),
                serde_json::json!({
                    "timestamp": "2026-01-01T00:00:02Z", "ordinal": 3, "type": "event_msg",
                    "payload": {
                        "type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings
                    }
                }),
            ];
            let body: String = lines
                .iter()
                .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
                .collect();
            std::fs::write(&shard, body).unwrap();

            let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
            let cols: std::collections::BTreeSet<String> = {
                let mut stmt = db.prepare("PRAGMA table_info(threads)").unwrap();
                stmt.query_map([], |r| r.get::<_, String>(1))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect()
            };
            let candidates = [
                ("id", rusqlite::types::Value::from(tid.clone())),
                (
                    "rollout_path",
                    rusqlite::types::Value::from(shard.to_string_lossy().into_owned()),
                ),
                (
                    "model_provider",
                    rusqlite::types::Value::from("halcyon".to_string()),
                ),
                ("model", rusqlite::types::Value::from(model.to_string())),
                (
                    "reasoning_effort",
                    rusqlite::types::Value::from("low".to_string()),
                ),
                (
                    "cwd",
                    rusqlite::types::Value::from(work.to_string_lossy().into_owned()),
                ),
                (
                    "title",
                    rusqlite::types::Value::from("synthetic".to_string()),
                ),
                (
                    "thread_source",
                    rusqlite::types::Value::from("user".to_string()),
                ),
                ("source", rusqlite::types::Value::from("vscode".to_string())),
                ("archived", rusqlite::types::Value::from(0)),
                ("created_at", rusqlite::types::Value::from(1)),
                ("updated_at", rusqlite::types::Value::from(2)),
                ("created_at_ms", rusqlite::types::Value::from(1000)),
                ("updated_at_ms", rusqlite::types::Value::from(2000)),
                ("recency_at", rusqlite::types::Value::from(2)),
                ("recency_at_ms", rusqlite::types::Value::from(2000)),
                ("tokens_used", rusqlite::types::Value::from(0)),
                ("has_user_event", rusqlite::types::Value::from(0)),
                (
                    "sandbox_policy",
                    rusqlite::types::Value::from("{\"type\":\"disabled\"}".to_string()),
                ),
                (
                    "approval_mode",
                    rusqlite::types::Value::from("never".to_string()),
                ),
                (
                    "history_mode",
                    rusqlite::types::Value::from("paginated".to_string()),
                ),
            ];
            let chosen: Vec<_> = candidates
                .into_iter()
                .filter(|(k, _)| cols.contains(*k))
                .collect();
            let names: Vec<&str> = chosen.iter().map(|(k, _)| *k).collect();
            let placeholders: Vec<String> = (1..=chosen.len()).map(|i| format!("?{i}")).collect();
            let sql = format!(
                "INSERT INTO threads ({}) VALUES ({})",
                names.join(", "),
                placeholders.join(", ")
            );
            let values: Vec<rusqlite::types::Value> = chosen.into_iter().map(|(_, v)| v).collect();
            db.execute(&sql, rusqlite::params_from_iter(values))
                .unwrap();
            tid
        };

        let probe_tid = make_task("hcy-kimi2/k3.2-flash");
        let explicit_tid = make_task("hcy-kimi2/k3.2-flash");
        let nonexplicit_tid = make_task("hcy-kimi2/k3.2-flash");

        std::fs::write(
            home.join("config.toml"),
            format!(
                "model_provider = \"openai\"\nmodel = \"hcy-kimi2/k3.1-pro-highspeed\"\nmodel_reasoning_effort = \"low\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nwire_api = \"responses\"\nexperimental_bearer_token = \"sk-loopback-dummy\"\n"
            ),
        )
        .unwrap();
        std::fs::write(
            home.join(crate::codex_integration::HALCYON_CATALOG_FILENAME),
            r#"{"models":[{"slug":"hcy-kimi/k3.2-flash"}]}"#,
        )
        .unwrap();

        // 直接验证官方行为：不带 -c 时即使传 modelProvider=halcyon 也报 modelProviderMismatch；
        // 使用 spawn_for_provider（-c model_provider="halcyon"）后 thread/resume 成功且保持 provider。
        {
            let mut plain_client = AppServerClient::spawn_with_args(
                &codex_exe,
                &work,
                &[
                    ("CODEX_HOME".to_string(), home_str.clone()),
                    ("HOME".to_string(), home_str.clone()),
                    (
                        "OPENAI_API_KEY".to_string(),
                        "sk-loopback-dummy".to_string(),
                    ),
                ],
                DISABLE_ARGS,
            )
            .expect("启动直接 probe app-server 失败");
            let plain_err = plain_client
                .resume_with_overrides(
                    &probe_tid,
                    Some("hcy-kimi/k3.2-flash"),
                    Some("halcyon"),
                    None,
                )
                .expect_err("不带 -c 且全局为 openai 时传 modelProvider 也应被官方拒绝");
            eprintln!("不带 -c 官方报错: {plain_err}");
            assert!(plain_err.contains("This chat uses halcyon"));
            drop(plain_client);

            let mut provider_client = AppServerClient::spawn_for_provider(
                &codex_exe,
                &work,
                &[("CODEX_HOME".to_string(), home_str.clone())],
                "halcyon",
            )
            .expect("spawn_for_provider 启动失败");
            provider_client
                .resume_with_overrides(
                    &probe_tid,
                    Some("hcy-kimi/k3.2-flash"),
                    Some("halcyon"),
                    None,
                )
                .expect("显式传任务 provider=halcyon 的官方 thread/resume 必须成功");
            drop(provider_client);
        }

        // 完整队列执行：全局 config.toml 是 openai + hcy-kimi2 遗留错配，且包含非显式 queue.target_provider=openai。
        let data_dir = tmp.path().join("data");
        let mut ar = AutoRepair::load(&data_dir);
        ar.queue.target_provider = "openai".to_string();
        ar.queue.target_model = "hcy-kimi/k3.2-flash".to_string();
        queue_model_item(
            &mut ar,
            &explicit_tid,
            Some(("halcyon", "hcy-kimi/k3.2-flash")),
        );
        queue_model_item(&mut ar, &nonexplicit_tid, None);
        crate::appserver::reset_test_spawn_for_provider();
        let summary = ar.execute_with_probe_summary(
            Some(&codex_exe),
            &work,
            &home,
            &mut |_, _, _, _, _| {},
            |_| false,
        );
        stop.store(true, Ordering::SeqCst);
        let _ = server_thread.join();

        assert!(!summary.paused, "不应暂停: {summary:?}");
        assert_eq!(
            summary.done, 2,
            "真实 app-server 路径应两个都完成: {summary:?}"
        );
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.items.len(), 2);
        assert_eq!(
            crate::appserver::test_spawn_for_provider_args(),
            vec!["halcyon".to_string()],
            "连续两个 halcyon 模型修复项必须复用同一 app-server 进程而非每项重启"
        );
        for entry in &summary.items {
            assert!(
                entry.details.iter().any(|d| d.contains("路径：app-server")),
                "必须真实走 app-server 而非快路径回退: {entry:?}"
            );
        }
        for tid in [&explicit_tid, &nonexplicit_tid] {
            let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
            let (prov, model): (String, String) = db
                .query_row(
                    "SELECT model_provider, model FROM threads WHERE id = ?1",
                    [tid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(prov, "halcyon");
            assert_eq!(model, "hcy-kimi/k3.2-flash");
            assert!(crate::model_repair::thread_provider_mismatch(
                &home.join("sessions"),
                tid,
                "halcyon",
            )
            .is_none());
        }
        assert!(!crate::migration::has_pending_migration(&home));
        let reqs = req_lines.lock().unwrap();
        assert!(
            !reqs.iter().any(|r| r.contains("/responses")),
            "模型修复 resume 不得向模型上游发送推理请求: {reqs:?}"
        );
        drop(ar);
    }

    fn merge_test_item(tid: &str, tm: &str, requires_validation: bool) -> QueueItem {
        QueueItem {
            thread_id: tid.to_string(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: Some("halcyon".to_string()),
            target_model: Some(tm.to_string()),
            target_cwd: None,
            requires_validation,
            automatic: false,
            retry_after_ms: 0,
            kinds: RepairKinds::model_only(),
        }
    }

    #[test]
    fn batch_remove_only_deletes_matching_snapshot_item() {
        let dir = tempfile::tempdir().unwrap();
        let mut ar = AutoRepair::load(dir.path());
        let orig_a = merge_test_item("t-a", "m-old", false);
        let orig_b = merge_test_item("t-b", "m-b", false);
        ar.queue.items = vec![orig_a.clone(), orig_b.clone()];
        let original_items = ar.queue.items.clone();

        // 用户在回调获得锁之前取消原项并为同 tid 重新入队新目标。
        let re_a = merge_test_item("t-a", "m-new", false);
        ar.queue.items.retain(|i| i.thread_id != "t-a");
        ar.queue.items.push(re_a.clone());

        assert!(
            !ar.remove_batch_item(&original_items, "t-a"),
            "同 tid 的新入队项不能被原批次结算回调删除"
        );
        assert_eq!(ar.queue.items, vec![orig_b.clone(), re_a]);

        assert!(ar.remove_batch_item(&original_items, "t-b"));
        assert_eq!(ar.queue.items.len(), 1);
        assert_eq!(ar.queue.items[0].thread_id, "t-a");
    }

    #[test]
    fn batch_merge_preserves_concurrent_mutations_and_updates_untouched_pending() {
        let dir = tempfile::tempdir().unwrap();
        let mut ar = AutoRepair::load(dir.path());
        let orig_b = merge_test_item("t-b", "m-b", false);
        let orig_cancel = merge_test_item("t-cancel", "m-c", false);
        let mut orig_mod = merge_test_item("t-mod", "m-mod-old", false);
        orig_mod.kinds.images = true;
        let orig_val = merge_test_item("t-val", "m-val", true);
        ar.queue.items = vec![
            orig_b.clone(),
            orig_cancel.clone(),
            orig_mod.clone(),
            orig_val.clone(),
        ];
        ar.queue.image_slim_selections.insert(
            "t-mod".to_string(),
            crate::image_slim::ImageSlimSelection {
                source_fingerprint: "fp-old".to_string(),
                slim_image_ids: vec!["i1".to_string()],
            },
        );
        let original_items = ar.queue.items.clone();

        // worker 剩余状态：只保留未完成的 Pending 项；t-b 未被用户改动但 retry_after_ms 被 worker 推迟。
        let mut worker_queue = ar.queue.clone();
        worker_queue.target_model = "stale-worker-target".to_string();
        let mut w_b = orig_b.clone();
        w_b.retry_after_ms = 7777;
        worker_queue.items = vec![w_b, orig_cancel.clone(), orig_mod.clone(), orig_val.clone()];
        worker_queue.image_slim_selections.insert(
            "t-gone".to_string(),
            crate::image_slim::ImageSlimSelection {
                source_fingerprint: "fp-stale".to_string(),
                slim_image_ids: vec!["i9".to_string()],
            },
        );

        // 执行期间用户在共享队列上的并发改动：
        ar.queue.items.retain(|i| i.thread_id != "t-cancel");
        let mut modified_mod = merge_test_item("t-mod", "m-mod-user", false);
        modified_mod.kinds.images = true;
        for item in &mut ar.queue.items {
            if item.thread_id == "t-mod" {
                *item = modified_mod.clone();
            }
        }
        let added = merge_test_item("t-new", "m-new", false);
        ar.queue.items.push(added.clone());
        ar.queue.target_model = "user-target".to_string();
        ar.queue.retry_after_ms = 4444;
        ar.queue.image_slim_selections.insert(
            "t-mod".to_string(),
            crate::image_slim::ImageSlimSelection {
                source_fingerprint: "fp-user".to_string(),
                slim_image_ids: vec!["i2".to_string(), "i3".to_string()],
            },
        );

        ar.merge_batch_result(&original_items, &worker_queue);

        let by_tid = |tid: &str| ar.queue.items.iter().find(|i| i.thread_id == tid);
        assert_eq!(by_tid("t-b").map(|i| i.retry_after_ms), Some(7777));
        assert!(
            by_tid("t-cancel").is_none(),
            "用户已取消项不得被 worker 复活"
        );
        assert_eq!(
            by_tid("t-mod"),
            Some(&modified_mod),
            "用户改过的目标不被 worker 覆盖"
        );
        assert_eq!(by_tid("t-new"), Some(&added), "并发新增项不得丢失");
        assert_eq!(by_tid("t-val").map(|i| i.requires_validation), Some(true));
        assert_eq!(ar.queue.target_model, "user-target");
        assert_eq!(ar.queue.retry_after_ms, 4444);
        assert_eq!(
            ar.queue.image_slim_selections["t-mod"].source_fingerprint, "fp-user",
            "执行期间的图片选择修改不得被覆盖"
        );
        assert!(
            !ar.queue.image_slim_selections.contains_key("t-gone"),
            "已不存在的 pending 图片项的残留选择必须被清理"
        );
    }

    #[test]
    fn batch_merge_persists_consistent_queue_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mut ar = AutoRepair::load(dir.path());
        ar.queue.target_model = "m0".to_string();
        ar.queue.items = vec![merge_test_item("t-1", "m1", false)];
        ar.save();
        let original_items = ar.queue.items.clone();
        let worker_queue = ar.queue.clone();

        ar.queue.items.push(merge_test_item("t-2", "m2", false));
        ar.queue.target_model = "m-user".to_string();
        ar.merge_batch_result(&original_items, &worker_queue);
        ar.save();

        let loaded = AutoRepair::load(dir.path());
        assert_eq!(loaded.queue.items, ar.queue.items);
        assert_eq!(loaded.queue.target_model, ar.queue.target_model);
        assert_eq!(loaded.queue.target_provider, ar.queue.target_provider);
        assert_eq!(loaded.queue.items.len(), 2);
        assert_eq!(loaded.queue.target_model, "m-user");
    }

    #[test]
    fn batch_execution_concurrent_changes_not_lost_resurrected_or_overwritten_on_disk() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let b_tid = uuid::Uuid::new_v4().to_string();
        let b_shard = f
            .home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{b_tid}.jsonl"));
        let settings = serde_json::json!({
            "model": "hcy-kimi2/k3.2-flash", "model_provider_id": "halcyon", "cwd": f.work,
            "reasoning_effort": "low",
            "approval_policy": "never", "approvals_reviewer": "user",
            "permission_profile": {"type": "disabled"},
            "collaboration_mode": {"mode": "default", "settings": {"model": "hcy-kimi2/k3.2-flash", "reasoning_effort": "low"}}
        });
        let b_lines = [
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
                "payload": {"id": b_tid, "session_id": b_tid, "model_provider": "halcyon", "cwd": f.work, "timestamp": "2026-01-01T00:00:00Z", "source": "vscode", "thread_source": "user"}
            }),
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:02Z", "ordinal": 2, "type": "event_msg",
                "payload": {"type": "thread_settings_applied", "thread_id": b_tid, "thread_settings": settings}
            }),
        ];
        let b_body: String = b_lines
            .iter()
            .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
            .collect();
        std::fs::write(&b_shard, b_body).unwrap();
        let db = rusqlite::Connection::open(f.home.join("state_5.sqlite")).unwrap();
        db.execute(
            "INSERT INTO threads (id, title, cwd, model_provider, model, reasoning_effort, thread_source, archived, created_at, updated_at, rollout_path, source) VALUES (?1, 'b', ?2, 'halcyon', 'hcy-kimi2/k3.2-flash', 'low', 'user', 0, 1, 2, ?3, 'vscode')",
            rusqlite::params![b_tid, f.work.to_string_lossy(), b_shard.to_string_lossy()],
        )
        .unwrap();
        drop(db);

        let mut worker = AutoRepair::load(&f.data_dir);
        queue_model_item(
            &mut worker,
            &f.tid,
            Some(("halcyon", "hcy-kimi/k3.2-flash")),
        );
        queue_model_item(
            &mut worker,
            &b_tid,
            Some(("halcyon", "hcy-kimi/k3.2-flash")),
        );
        worker.save();
        let mut live = AutoRepair::load(&f.data_dir);
        let original_items = worker.queue.items.clone();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_in_cb = stop.clone();
        let a_tid = f.tid.clone();
        let b_tid_cb = b_tid.clone();
        let re_a = merge_test_item(&a_tid, "hcy-kimi/re-enqueued", false);
        let re_a_cb = re_a.clone();
        let c_tid = uuid::Uuid::new_v4().to_string();
        let c_item = merge_test_item(&c_tid, "hcy-kimi/concurrent-new", true);
        let c_cb = c_item.clone();
        let mut remove_tid_seen = None;

        let summary = worker.execute_with_probe_summary(
            None,
            &f.work,
            &f.home,
            &mut |_, _, tid, _, _| {
                if tid == a_tid {
                    // 用户并发操作先于回调获取锁发生：取消旧 A 与 B、同 tid 重新入队 A、新增 C、改队列目标。
                    live.queue
                        .items
                        .retain(|i| i.thread_id != a_tid && i.thread_id != b_tid_cb);
                    live.queue.items.push(re_a_cb.clone());
                    live.queue.items.push(c_cb.clone());
                    live.queue.target_model = "user-queue-target".to_string();
                    stop_in_cb.store(true, Ordering::SeqCst);
                    live.remove_batch_item(&original_items, tid);
                    remove_tid_seen = Some(tid.to_string());
                }
            },
            move |_| stop.load(Ordering::SeqCst),
        );

        assert_eq!(summary.done, 1, "第一项 A 必须真实完成: {summary:?}");
        assert!(summary.paused, "stop 后 B 不得继续执行: {summary:?}");
        assert_eq!(remove_tid_seen.as_deref(), Some(a_tid.as_str()));
        assert_eq!(
            fixture_db_model(&f),
            ("halcyon".to_string(), "hcy-kimi/k3.2-flash".to_string())
        );

        live.merge_batch_result(&original_items, &worker.queue);
        live.save();
        let persisted = AutoRepair::load(&f.data_dir);

        for q in [&live.queue, &persisted.queue] {
            assert!(
                q.items.iter().any(|i| i.thread_id == a_tid && i == &re_a),
                "结算后同 tid 新入队项不得被删除或覆盖: {:?}",
                q.items
            );
            assert!(q.items.iter().any(|i| i == &c_item), "并发新增项不得丢失");
            assert!(
                q.items.iter().all(|i| i.thread_id != b_tid),
                "执行期间被取消且未处理的 B 不得被复活"
            );
            assert_eq!(q.target_model, "user-queue-target");
        }
        assert_eq!(persisted.queue.items, live.queue.items);

        let db = rusqlite::Connection::open(f.home.join("state_5.sqlite")).unwrap();
        let b_model: String = db
            .query_row("SELECT model FROM threads WHERE id = ?1", [&b_tid], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            b_model, "hcy-kimi2/k3.2-flash",
            "B 的原始任务模型不应被改动"
        );
        drop(db);
    }

    #[test]
    #[ignore = "显式运行：需要本机捆绑 codex.exe app-server（隔离临时 CODEX_HOME，不访问真实上游）"]
    fn real_appserver_cwd_repair_keeps_task_provider_model_effort_across_providers() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(codex_exe) = crate::appserver::default_install_root()
            .and_then(|root| crate::appserver::find_codex_exe(&root))
        else {
            eprintln!("未找到本机捆绑 codex.exe，跳过");
            return;
        };
        const DISABLE_ARGS: &[&str] = &[
            "--disable",
            "plugins",
            "--disable",
            "plugin_discovery_prefetch",
            "--disable",
            "remote_plugin",
            "--disable",
            "apps",
            "--disable",
            "tool_suggest",
        ];
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("codex-home");
        let old_cwd = tmp.path().join("old-cwd");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&old_cwd).unwrap();
        let home_str = clean_path_string(&home);
        {
            let init = AppServerClient::spawn_with_args(
                &codex_exe,
                &old_cwd,
                &[
                    ("CODEX_HOME".to_string(), home_str.clone()),
                    ("HOME".to_string(), home_str.clone()),
                    (
                        "OPENAI_API_KEY".to_string(),
                        "sk-loopback-dummy".to_string(),
                    ),
                ],
                DISABLE_ARGS,
            )
            .expect("初始化隔离 state_5 schema 失败");
            drop(init);
        }
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:9/v1\"\nwire_api = \"responses\"\nexperimental_bearer_token = \"sk-loopback-dummy\"\n\n[model_providers.relay_x]\nname = \"Relay\"\nbase_url = \"http://127.0.0.1:9/v1\"\nwire_api = \"responses\"\nexperimental_bearer_token = \"sk-loopback-dummy\"\n",
        )
        .unwrap();

        let specs = [
            ("halcyon", "hcy-kimi/k3.2-flash", "medium"),
            ("halcyon", "hcy-kimi/k3.2-flash", "low"),
            ("relay_x", "m-x", "medium"),
        ];
        let mut expected = Vec::new();
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        for (idx, (prov, model, effort)) in specs.iter().enumerate() {
            let tid = uuid::Uuid::new_v4().to_string();
            let target_dir = tmp.path().join(format!("target-{idx}"));
            std::fs::create_dir_all(&target_dir).unwrap();
            let shard = home
                .join("sessions")
                .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
            std::fs::create_dir_all(shard.parent().unwrap()).unwrap();
            let settings = serde_json::json!({
                "model": model, "model_provider_id": prov, "cwd": old_cwd,
                "reasoning_effort": effort,
                "approval_policy": "never", "approvals_reviewer": "user",
                "permission_profile": {"type": "disabled"},
                "collaboration_mode": {"mode": "default", "settings": {"model": model, "reasoning_effort": effort}}
            });
            let lines = [
                serde_json::json!({
                    "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
                    "payload": {
                        "id": tid, "session_id": tid, "model_provider": prov, "cwd": old_cwd,
                        "timestamp": "2026-01-01T00:00:00Z", "runtime_workspace_roots": [old_cwd],
                        "originator": "Codex Desktop", "cli_version": "0.179.0",
                        "source": "vscode", "thread_source": "user", "history_mode": "paginated",
                        "base_instructions": { "text": "You are Codex.", "provenance": { "type": "model", "model": model } }
                    }
                }),
                serde_json::json!({
                    "timestamp": "2026-01-01T00:00:01Z", "ordinal": 2, "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "synthetic" }] }
                }),
                serde_json::json!({
                    "timestamp": "2026-01-01T00:00:02Z", "ordinal": 3, "type": "event_msg",
                    "payload": { "type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings }
                }),
            ];
            let body: String = lines
                .iter()
                .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
                .collect();
            std::fs::write(&shard, body).unwrap();
            let cols: std::collections::BTreeSet<String> = {
                let mut stmt = db.prepare("PRAGMA table_info(threads)").unwrap();
                stmt.query_map([], |r| r.get::<_, String>(1))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect()
            };
            let candidates = [
                ("id", rusqlite::types::Value::from(tid.clone())),
                (
                    "rollout_path",
                    rusqlite::types::Value::from(shard.to_string_lossy().into_owned()),
                ),
                (
                    "model_provider",
                    rusqlite::types::Value::from(prov.to_string()),
                ),
                ("model", rusqlite::types::Value::from(model.to_string())),
                (
                    "reasoning_effort",
                    rusqlite::types::Value::from(effort.to_string()),
                ),
                (
                    "cwd",
                    rusqlite::types::Value::from(old_cwd.to_string_lossy().into_owned()),
                ),
                (
                    "title",
                    rusqlite::types::Value::from("cwd-test".to_string()),
                ),
                (
                    "thread_source",
                    rusqlite::types::Value::from("user".to_string()),
                ),
                ("source", rusqlite::types::Value::from("vscode".to_string())),
                ("archived", rusqlite::types::Value::from(0)),
                ("created_at", rusqlite::types::Value::from(1)),
                ("updated_at", rusqlite::types::Value::from(2)),
                ("created_at_ms", rusqlite::types::Value::from(1000)),
                ("updated_at_ms", rusqlite::types::Value::from(2000)),
                ("recency_at", rusqlite::types::Value::from(2)),
                ("recency_at_ms", rusqlite::types::Value::from(2000)),
                ("tokens_used", rusqlite::types::Value::from(0)),
                ("has_user_event", rusqlite::types::Value::from(0)),
                (
                    "sandbox_policy",
                    rusqlite::types::Value::from("{\"type\":\"disabled\"}".to_string()),
                ),
                (
                    "approval_mode",
                    rusqlite::types::Value::from("never".to_string()),
                ),
                (
                    "history_mode",
                    rusqlite::types::Value::from("paginated".to_string()),
                ),
            ];
            let chosen: Vec<_> = candidates
                .into_iter()
                .filter(|(k, _)| cols.contains(*k))
                .collect();
            let names: Vec<&str> = chosen.iter().map(|(k, _)| *k).collect();
            let placeholders: Vec<String> = (1..=chosen.len()).map(|i| format!("?{i}")).collect();
            let sql = format!(
                "INSERT INTO threads ({}) VALUES ({})",
                names.join(", "),
                placeholders.join(", ")
            );
            let values: Vec<rusqlite::types::Value> = chosen.into_iter().map(|(_, v)| v).collect();
            db.execute(&sql, rusqlite::params_from_iter(values))
                .unwrap();
            expected.push((
                tid,
                prov.to_string(),
                model.to_string(),
                effort.to_string(),
                target_dir,
            ));
        }
        drop(db);

        // 直接驱动 runner 验证 client 复用策略：同 provider 连续项复用进程，切 provider 重建。
        {
            let mut client: Option<AppServerClient> = None;
            let mut client_provider: Option<String> = None;
            let mut spawn_error: Option<String> = None;
            let mut batch_snapshot = None;
            let mut snapshot_attempted = false;
            let pid_atomic = std::sync::atomic::AtomicU32::new(0);
            let mut runner = CwdRepairRunner {
                codex_home: &home,
                codex_exe: Some(&codex_exe),
                work_cwd: &old_cwd,
                client: &mut client,
                client_provider: &mut client_provider,
                spawn_error: &mut spawn_error,
                active_child_pid: &pid_atomic,
                batch_snapshot: &mut batch_snapshot,
                snapshot_attempted: &mut snapshot_attempted,
            };
            let mut pids = Vec::new();
            for (idx, (tid, _, _, _, target_dir)) in expected.iter().enumerate() {
                let tdir = tmp.path().join(format!("direct-target-{idx}"));
                std::fs::create_dir_all(&tdir).unwrap();
                let _ = target_dir;
                let step = runner.dispatch(tid, &tdir, &|| true);
                assert!(matches!(step, ModelRepairStep::Done(_)), "{step:?}");
                pids.push(runner.client.as_ref().map(|c| c.pid()).unwrap_or(0));
            }
            assert_ne!(pids[0], 0);
            assert_eq!(
                pids[0], pids[1],
                "连续同 provider 的 CWD 项应复用同一 app-server"
            );
            assert_ne!(
                pids[1], pids[2],
                "provider 变化时必须重建 app-server client"
            );
        }

        let mut ar = AutoRepair::load(&tmp.path().join("data"));
        for (tid, _, _, _, target_dir) in &expected {
            ar.queue.items.push(QueueItem {
                thread_id: tid.clone(),
                title: None,
                project: None,
                status: QueueStatus::Pending,
                migration_from: None,
                target_provider: None,
                target_model: None,
                target_cwd: Some(target_dir.to_string_lossy().into_owned()),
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
        }
        let summary = ar.execute_with_probe_summary(
            Some(&codex_exe),
            &old_cwd,
            &home,
            &mut |_, _, _, _, _| {},
            |_| false,
        );
        assert_eq!(
            summary.done, 3,
            "3 个跨 provider CWD 修复应全部完成: {summary:?}"
        );
        assert_eq!(summary.failed, 0, "{summary:?}");
        assert_eq!(
            summary.skipped, 0,
            "不应因全局 openai 而跳过 CWD 修复: {summary:?}"
        );
        for entry in &summary.items {
            assert!(
                entry.details.iter().any(|d| d.contains("路径：app-server")),
                "CWD 修复必须走官方 app-server 路径: {entry:?}"
            );
        }
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        for (tid, prov, model, effort, target_dir) in &expected {
            let (ap, am, ae, acwd): (String, String, String, String) = db
                .query_row(
                    "SELECT model_provider, model, reasoning_effort, cwd FROM threads WHERE id = ?1",
                    [tid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(&ap, prov, "provider 不得改变");
            assert_eq!(&am, model, "model 不得改变");
            assert_eq!(&ae, effort, "effort 不得改变");
            assert_eq!(
                PathBuf::from(&acwd).canonicalize().ok(),
                target_dir.canonicalize().ok(),
                "DB cwd 必须更新为目标目录"
            );
            assert!(
                crate::model_repair::thread_provider_mismatch(&home.join("sessions"), tid, prov,)
                    .is_none(),
                "分片权威 provider 不得改变"
            );
        }
        drop(db);
        assert!(!crate::migration::has_pending_migration(&home));
    }

    #[test]
    fn cwd_resume_skip_reason_does_not_reuse_model_provider_wording() {
        assert_eq!(
            cwd_resume_skip_reason("This chat uses halcyon, but your current provider is openai"),
            None
        );
        assert_eq!(
            cwd_resume_skip_reason("cannot change this thread's model provider"),
            None
        );
        assert!(
            cwd_resume_skip_reason("cannot resume an unloaded multi-agent v2 sub-agent")
                .is_some_and(|s| !s.contains("模型"))
        );
        assert_eq!(
            cwd_resume_skip_reason("no rollout found"),
            Some("找不到任务历史文件")
        );
    }

    #[test]
    fn s3_perf_execute_batch_current_ownership_avoids_full_inventory_scan_file() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let mut ar = AutoRepair::load(&f.data_dir);
        queue_model_item(&mut ar, &f.tid, Some(("halcyon", "hcy-kimi/k3.2-flash")));
        crate::repair::reset_test_io_counters();
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(summary.done, 1, "{summary:?}");
        assert_eq!(
            crate::repair::test_io_counters(),
            (0, 0),
            "execute_with_probe_summary 起始的 current_ownership 不得跑全量图片/scan_file 扫描"
        );
    }

    #[test]
    fn s2_non_explicit_model_repair_rejects_model_only_in_cache_not_provider_catalog() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        std::fs::write(
            f.home.join("models_cache.json"),
            r#"{"models":[{"slug":"hcy-ghost/stale-cache"}]}"#,
        )
        .unwrap();
        let mut ar = AutoRepair::load(&f.data_dir);
        ar.queue.target_provider = "halcyon".to_string();
        ar.queue.target_model = "hcy-ghost/stale-cache".to_string();
        queue_model_item(&mut ar, &f.tid, None);
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(
            summary.done, 0,
            "不在当前任务 provider 模型目录中的缓存残留不得作为非显式目标写入: {summary:?}"
        );
        assert_eq!(
            fixture_db_model(&f),
            ("halcyon".to_string(), "hcy-kimi2/k3.2-flash".to_string()),
            "任务模型不应被改成缓存残留 ghost 模型"
        );
    }

    #[test]
    fn s2_live_halcyon_models_override_stale_disk_catalog_in_both_directions() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi2/removed", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let mut ar = AutoRepair::load(&f.data_dir);
        ar.set_halcyon_models(["hcy-kimi/fresh-only".to_string()].into_iter().collect());
        ar.queue.target_provider = "halcyon".to_string();
        ar.queue.target_model = "hcy-kimi2/removed".to_string();
        queue_model_item(&mut ar, &f.tid, None);
        let stale =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(
            stale.done, 0,
            "磁盘目录残留但已不在 live 路由的模型不得执行: {stale:?}"
        );
        assert_eq!(
            fixture_db_model(&f),
            ("halcyon".to_string(), "hcy-kimi2/k3.2-flash".to_string())
        );

        ar.queue.items.clear();
        ar.queue.target_model = "hcy-kimi/fresh-only".to_string();
        queue_model_item(&mut ar, &f.tid, None);
        let fresh =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(
            fresh.done, 1,
            "live 路由中的新模型即使未写磁盘目录也应可用: {fresh:?}"
        );
        assert_eq!(
            fixture_db_model(&f),
            ("halcyon".to_string(), "hcy-kimi/fresh-only".to_string())
        );
    }

    #[test]
    fn s5_explicit_migration_guard_uses_cached_registration_check() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let mut ar = AutoRepair::load(&f.data_dir);
        ar.queue.items.push(QueueItem {
            thread_id: f.tid.clone(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: Some("halcyon".to_string()),
            target_provider: Some("openai".to_string()),
            target_model: Some("gpt-5".to_string()),
            target_cwd: None,
            requires_validation: false,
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
        crate::migration::reset_test_list_registered_calls();
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(summary.done, 1, "显式跨 provider 迁移必须成功: {summary:?}");
        let calls = crate::migration::test_list_registered_calls();
        assert!(
            calls <= 3,
            "显式迁移 guard 不得每次重读解析 config.toml（实测 list_registered_providers 调用 {calls} 次）"
        );
    }

    #[test]
    fn explicit_guard_config_fingerprint_rejects_equal_length_change_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, b"model_provider='first'\n").unwrap();
        let initial =
            crate::config::bounded_file_sha256(&cfg, crate::config::MAX_CONFIG_FILE_BYTES);
        assert!(initial.is_some());
        assert!(config_content_unchanged(&cfg, initial));

        std::fs::write(&cfg, b"model_provider='other'\n").unwrap();
        assert!(
            !config_content_unchanged(&cfg, initial),
            "等长内容变更必须使显式迁移 guard fail closed"
        );

        std::fs::write(&cfg, b"model_provider='first'\n").unwrap();
        assert!(
            config_content_unchanged(&cfg, initial),
            "恢复原始内容后指纹应再次匹配"
        );

        std::fs::remove_file(&cfg).unwrap();
        assert!(
            !config_content_unchanged(&cfg, initial),
            "配置文件不可读时 guard 必须 fail closed"
        );

        std::fs::write(&cfg, b"model_provider='first'\n").unwrap();
        assert!(
            !config_content_unchanged(&cfg, None),
            "进入 guard 前配置不可读（初始指纹 None）也必须 fail closed"
        );
    }

    #[test]
    fn s5_non_explicit_migration_guard_reuses_model_info_cache() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let mut ar = AutoRepair::load(&f.data_dir);
        ar.queue.target_provider = "openai".to_string();
        ar.queue.target_model = "gpt-5".to_string();
        ar.queue.items.push(QueueItem {
            thread_id: f.tid.clone(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: Some("halcyon".to_string()),
            target_provider: None,
            target_model: None,
            target_cwd: None,
            requires_validation: false,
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
        crate::rewrite::reset_test_model_info_builds();
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(summary.done, 1, "非显式迁移必须成功: {summary:?}");
        let builds = crate::rewrite::test_model_info_builds();
        assert!(
            builds <= 4,
            "非显式迁移 guard 应命中 ModelInfoCache 而非每次重建（实测 from_settings 调用 {builds} 次）"
        );
    }

    fn add_s5_model_task(home: &Path, work: &Path, provider: &str, model: &str) -> String {
        let tid = uuid::Uuid::new_v4().to_string();
        let shard = home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        let settings = serde_json::json!({
            "model": model, "model_provider_id": provider, "cwd": work,
            "reasoning_effort": "low",
            "approval_policy": "never", "approvals_reviewer": "user",
            "permission_profile": {"type": "disabled"},
            "collaboration_mode": {"mode": "default", "settings": {"model": model, "reasoning_effort": "low"}}
        });
        let lines = [
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
                "payload": {"id": tid, "session_id": tid, "model_provider": provider, "cwd": work, "timestamp": "2026-01-01T00:00:00Z", "source": "vscode", "thread_source": "user"}
            }),
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:02Z", "ordinal": 2, "type": "event_msg",
                "payload": {"type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings}
            }),
        ];
        let body: String = lines
            .iter()
            .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
            .collect();
        std::fs::write(&shard, body).unwrap();
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute(
            "INSERT INTO threads (id, title, cwd, model_provider, model, reasoning_effort, thread_source, archived, created_at, updated_at, rollout_path, source) VALUES (?1, 't', ?2, ?3, ?4, 'low', 'user', 0, 1, 2, ?5, 'vscode')",
            rusqlite::params![
                tid,
                work.to_string_lossy(),
                provider,
                model,
                shard.to_string_lossy()
            ],
        )
        .unwrap();
        drop(db);
        tid
    }

    #[test]
    fn s5_model_repair_app_server_reuses_consecutive_provider_only() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let f = setup_model_provider_fixture(
            "openai",
            "gpt-5",
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let t2 = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-kimi2/k3.2-flash");
        let t3 = add_s5_model_task(&f.home, &f.work, "openai", "gpt-5-old");
        let t4 = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-kimi2/k3.2-flash");
        let mut ar = AutoRepair::load(&f.data_dir);
        queue_model_item(&mut ar, &f.tid, Some(("halcyon", "hcy-kimi/k3.2-flash")));
        queue_model_item(&mut ar, &t2, Some(("halcyon", "hcy-kimi/k3.2-flash")));
        queue_model_item(&mut ar, &t3, Some(("openai", "gpt-5")));
        queue_model_item(&mut ar, &t4, Some(("halcyon", "hcy-kimi/k3.2-flash")));

        let missing_exe = f.home.join("no-such-codex-exe-9f3a.exe");
        crate::appserver::reset_test_spawn_for_provider();
        let summary = ar.execute_with_probe_summary(
            Some(&missing_exe),
            &f.work,
            &f.home,
            &mut |_, _, _, _, _| {},
            |_| false,
        );
        assert_eq!(
            summary.done, 4,
            "app-server 不可用时应全部走快路径完成: {summary:?}"
        );
        assert!(
            !summary.paused,
            "不得因子进程状态误判外部 Codex 而中止: {summary:?}"
        );
        assert_eq!(
            crate::appserver::test_spawn_for_provider_args(),
            vec![
                "halcyon".to_string(),
                "openai".to_string(),
                "halcyon".to_string()
            ],
            "连续同 provider 项只发起一次 spawn；provider 变化再切回时各重启一次"
        );
    }
}
