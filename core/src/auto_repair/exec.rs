//! 离线修复执行引擎：Codex 进程守卫、图片瘦身/根目录/模型/迁移执行、快路径与 app-server resume、批处理摘要。

use super::history::RepairRecord;
use super::queue::{AutoRepairQueue, QueueItem, QueueStatus, RepairKinds};
use super::{clean_path_string, warn_provider_model_mismatch, AutoRepair};
use crate::appserver::AppServerClient;
use crate::rewrite::ModelInfo;
use crate::roots_repair::repair_stale_roots;
use serde::Serialize;
use std::path::{Path, PathBuf};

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
    /// 本实际结算项的修复类型（供 UI 按事件精确清理，兼容旧字段不改动 outcome）。
    pub kinds: RepairKinds,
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

pub(super) fn is_external_codex_running(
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

pub(super) fn reset_projection_after_mutation(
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

pub(super) fn run_image_slim_pipeline(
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

pub(super) fn sanitize_batch_detail(line: &str) -> String {
    let cleaned = if let Some(rest) = line.strip_prefix("备份 ") {
        // 跨平台提取末段：同时识别 `/` 与 `\`，不依赖宿主 Path 分隔符语义；
        // 空段、根路径或末端分隔符一律保守返回「备份已创建」。
        if rest.contains('/') || rest.contains('\\') {
            let trimmed = rest.trim_end();
            let name = if trimmed.is_empty() || trimmed.ends_with('/') || trimmed.ends_with('\\') {
                None
            } else {
                trimmed
                    .rsplit(['/', '\\'])
                    .next()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            match name {
                Some(file) if !file.ends_with(':') => format!("备份 {file}"),
                _ => "备份已创建".to_string(),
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
    pub(super) fn record(self, counts: &mut RepairCounts) -> &'static str {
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

pub(super) fn resume_skip_reason(message: &str) -> Option<&'static str> {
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
pub(super) fn cwd_resume_skip_reason(message: &str) -> Option<&'static str> {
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
pub(super) enum ModelRepairStep {
    Done(Vec<String>),
    Skipped(String),
    RetryLater,
    Abort,
    Failed(String),
}

pub(super) fn dispatch_same_provider_model_repair(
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

pub(super) fn resolve_effective_model_target(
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

pub(super) fn explicit_guard_snapshot_matches(
    initial: Option<([u8; 32], bool)>,
    current: Option<([u8; 32], bool)>,
) -> bool {
    matches!(
        (initial, current),
        (Some((initial_hash, true)), Some((now_hash, true))) if initial_hash == now_hash
    )
}

pub(super) struct CwdRepairRunner<'a> {
    pub(super) codex_home: &'a Path,
    pub(super) codex_exe: Option<&'a Path>,
    pub(super) work_cwd: &'a Path,
    pub(super) client: &'a mut Option<AppServerClient>,
    pub(super) client_provider: &'a mut Option<String>,
    pub(super) spawn_error: &'a mut Option<String>,
    pub(super) active_child_pid: &'a std::sync::atomic::AtomicU32,
    pub(super) batch_snapshot: &'a mut Option<crate::migration::BatchSnapshot>,
    pub(super) snapshot_attempted: &'a mut bool,
}

impl CwdRepairRunner<'_> {
    pub(super) fn fast_fallback(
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

    pub(super) fn dispatch(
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

pub(super) fn now_ms() -> u64 {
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

impl AutoRepair {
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
        let live_halcyon_provider = self.live_halcyon_models_provider.clone();
        let fallback_halcyon_models = self.halcyon_models.clone();
        // 同 provider 模型修复复用 app-server：仅健康存活且同 provider 复用；退出、provider 变化或 resume 出错后释放重建。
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
            let requested_kinds = self.queue.items[i].kinds;
            let kinds = requested_kinds;
            let mut completed_kinds = RepairKinds {
                model: false,
                migration: false,
                cwd: false,
                roots: false,
                lineage: false,
                images: false,
            };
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
                    // 进入事务前与每次 guard 均只读一次 config.toml 有界字节：内容哈希与目标注册状态
                    // 来自同一份字节；内容变更、注册撤销或读取失败/超限一律 fail-closed。
                    let initial_snap =
                        crate::migration::explicit_guard_config_snapshot(codex_home, &tp);
                    let guard = || {
                        if is_external_codex_running(&active_child_pid, &running)
                            || !crate::config::is_provider_model_compatible(&tp, &tm)
                        {
                            return false;
                        }
                        explicit_guard_snapshot_matches(
                            initial_snap,
                            crate::migration::explicit_guard_config_snapshot(codex_home, &tp),
                        )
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
            if kinds.migration && errors.is_empty() {
                completed_kinds.migration = true;
                self.queue.items[i].kinds.migration = false;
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
                        ModelRepairStep::Done(msgs) => {
                            completed_kinds.cwd = true;
                            self.queue.items[i].kinds.cwd = false;
                            details.extend(msgs);
                        }
                        ModelRepairStep::Skipped(msg) => {
                            skipped = true;
                            details.push(msg);
                        }
                        ModelRepairStep::RetryLater => {
                            self.queue.items[i].retry_after_ms = now_ms() + 30_000;
                            self.save_pending_snapshot();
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
                if errors.is_empty() {
                    completed_kinds.roots = true;
                    self.queue.items[i].kinds.roots = false;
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
                if errors.is_empty() {
                    // 图片瘦身（含联动血缘检查）成功：立即消费 selection 并清待执行位，暂停后绝不重跑。
                    completed_kinds.images = true;
                    self.queue.items[i].kinds.images = false;
                    self.queue.image_slim_selections.remove(&thread_id);
                    if kinds.lineage {
                        completed_kinds.lineage = true;
                        self.queue.items[i].kinds.lineage = false;
                    }
                }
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
                if errors.is_empty() {
                    completed_kinds.lineage = true;
                    self.queue.items[i].kinds.lineage = false;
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
                                let available =
                                    crate::model_repair::task_provider_models_for_execution(
                                        &model_info_cache,
                                        codex_home,
                                        &tp,
                                        live_halcyon_provider.as_deref(),
                                        fallback_halcyon_models.as_ref(),
                                    );
                                if available.contains(target.trim()) {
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
                    let live_for_guard = live_halcyon_provider.clone();
                    let fallback_for_guard = fallback_halcyon_models.clone();
                    let target_still_allowed = || {
                        let available = crate::model_repair::task_provider_models_for_execution(
                            &model_info_cache,
                            codex_home,
                            &task_provider,
                            live_for_guard.as_deref(),
                            fallback_for_guard.as_ref(),
                        );
                        crate::config::is_provider_model_compatible(&task_provider, &target)
                            && (is_explicit || available.contains(target.trim()))
                    };
                    // 连续同 provider 模型项复用 model_client；先关闭 cwd 遗留 client，保证同一时刻最多一个代理子进程。
                    client = None;
                    if model_client_tag.as_deref() != Some(task_provider.as_str()) {
                        model_client = None;
                        model_spawn_error = None;
                        model_client_tag = Some(task_provider.clone());
                    }
                    let model_client_dead = model_client
                        .as_mut()
                        .is_some_and(|c| !matches!(c.try_wait(), Ok(None)));
                    if model_client_dead {
                        model_client = None;
                        active_child_pid.store(0, std::sync::atomic::Ordering::Release);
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
                        // resume 出错或官方拒绝后释放 client（本项结果不盲重试），下一项重建；成功 Done 仍正常复用。
                        if !matches!(&step, ModelRepairStep::Done(_)) && model_client.is_some() {
                            model_client = None;
                            model_spawn_error = None;
                            model_client_tag = None;
                            active_child_pid.store(0, std::sync::atomic::Ordering::Release);
                        }
                        match step {
                            ModelRepairStep::Done(msgs) => {
                                completed_kinds.model = true;
                                self.queue.items[i].kinds.model = false;
                                details.extend(msgs);
                            }
                            ModelRepairStep::Skipped(msg) => {
                                skipped = true;
                                details.push(msg);
                            }
                            ModelRepairStep::RetryLater => {
                                self.queue.items[i].retry_after_ms = now_ms() + 30_000;
                                self.save_pending_snapshot();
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
            // 成功结算按实际完成 kinds 记录；失败/跳过保留本次请求 kinds 供诊断展示。
            let record_kinds = if outcome == RepairOutcome::Done && !completed_kinds.is_empty() {
                completed_kinds
            } else {
                requested_kinds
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
                kinds: record_kinds,
                outcome: outcome.record(&mut counts).into(),
                details,
                executed_at: jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S").to_string(),
                elapsed_ms: Some(elapsed_ms),
            });
            items.push(BatchRepairEntry {
                thread_id: thread_id.clone(),
                title: display_title,
                project: display_project,
                kinds: record_kinds,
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
