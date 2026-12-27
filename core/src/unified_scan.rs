//! 修复页统一扫描：汇总离线修复项与阻止模型修复的提供商冲突。
//!
//! 内容形态问题由请求出口实时保护，不在此处重复列出；这里保留模型、目录、
//! 血缘和图片瘦身等需要处理本地状态或 rollout 的类别。Codex 自动审查线程
//! （Guardian review）不是用户任务，也不进入普通修复结果。
//!
//! 指定任务时只检查所选线程的正文。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::model_repair::{
    evaluate_provider_and_model_mismatch, is_guardian_review_payload, load_display_index,
    scan_for_threads_with_options, GUARDIAN_REVIEW_SOURCE,
};
use crate::repair::{
    is_compressed_shard, is_repairable_lineage_break, is_rollout_shard, read_history_base,
    read_shard_first_line, shard_ref_id, shard_uncompressed_len,
};
use crate::rewrite::ModelInfo;
use crate::roots_repair::{scan_stale_roots, StaleRoot};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedTask {
    pub thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// 已知且不在模型目录中的当前模型。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_mismatch: Option<String>,
    /// 只读诊断。冲突时禁止模型修复，其他修复项仍独立保留。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_mismatch: Option<String>,
    pub can_migrate: bool,
    /// 是否属于已归档任务（只读诊断，禁止自动修复或提交修复）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    /// 目录失效明细。
    pub stale_roots: Vec<StaleRoot>,
    /// 可回填的血缘断链明细（history_base 偏移越过父分片 EOF）。
    pub lineage_breaks: Vec<LineageBreak>,
    /// 可离线瘦身的超大图片条目数（保留最近 5 张后）。
    pub oversized_images: usize,
}

/// 一条血缘断链。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LineageBreak {
    /// 断链子分片文件名。
    pub shard: String,
    /// 引用的父分片 id。
    pub parent_ref: String,
    /// 断链原因；父分片缺失只作底层诊断，不进入待修复列表。
    pub reason: String,
}

impl UnifiedTask {
    /// 仅统计真正的待修复问题；跨提供商差异不再视为任务故障，交由独立「更改提供商」处理。
    pub fn has_issues(&self) -> bool {
        self.model_mismatch.is_some()
            || !self.stale_roots.is_empty()
            || !self.lineage_breaks.is_empty()
            || self.oversized_images > 0
    }
}

#[derive(Default)]
struct Entry {
    title: Option<String>,
    project: Option<String>,
    model_mismatch: Option<String>,
    provider_mismatch: Option<String>,
    can_migrate: bool,
    archived: bool,
    stale_roots: Vec<StaleRoot>,
    lineage_breaks: Vec<LineageBreak>,
    oversized_images: usize,
}

/// cwd → 项目名（最后一段目录名）。
///
/// 必须同时认 `\` 与 `/`：rollout 里的 cwd 是**写入端平台**的写法
/// （Windows 会话写 `F:\Projects\X`），用宿主 `Path::file_name()` 解析会在
/// macOS 上把整条路径当成一个文件名（跨平台写入端形态）。
pub fn project_name_from_cwd(cwd: &str) -> Option<String> {
    let trimmed = cwd.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .rsplit(['\\', '/'])
        .next()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// 从 rollout 第一行 session_meta 提取 thread id 与项目名（cwd 目录名；支持 `.jsonl` 与 `.jsonl.zst`）。
fn extract_thread_meta(path: &Path) -> Option<(String, Option<String>, bool)> {
    let line = read_shard_first_line(path).ok()?;
    let record: Value = serde_json::from_str(&line).ok()?;
    let payload = record.get("payload")?;
    let thread_id = payload
        .get("id")
        .or_else(|| payload.get("session_id"))
        .and_then(Value::as_str)
        .map(str::to_string)?;
    let project = payload
        .get("cwd")
        .and_then(Value::as_str)
        .and_then(project_name_from_cwd);
    Some((thread_id, project, is_guardian_review_payload(payload)))
}

/// 全量统一扫描（默认不含已归档目录）。
pub fn scan_all(codex_home: &Path, sessions_root: &Path, info: &ModelInfo) -> Vec<UnifiedTask> {
    scan_selected_with_options(codex_home, sessions_root, info, None, false)
}

/// 全量统一扫描（可选纳入 `archived_sessions` 只读诊断）。
pub fn scan_all_with_options(
    codex_home: &Path,
    sessions_root: &Path,
    info: &ModelInfo,
    include_archived: bool,
) -> Vec<UnifiedTask> {
    scan_selected_with_options(codex_home, sessions_root, info, None, include_archived)
}

pub fn scan_selected(
    codex_home: &Path,
    sessions_root: &Path,
    info: &ModelInfo,
    selected: Option<&HashSet<String>>,
) -> Vec<UnifiedTask> {
    scan_selected_with_options(codex_home, sessions_root, info, selected, false)
}

pub fn scan_selected_with_options(
    codex_home: &Path,
    sessions_root: &Path,
    info: &ModelInfo,
    selected: Option<&HashSet<String>>,
    include_archived: bool,
) -> Vec<UnifiedTask> {
    let display = load_display_index(sessions_root);
    let mut map: HashMap<String, Entry> = HashMap::new();
    let mut guardian_threads = HashSet::new();

    // 1) 提供商与模型独立判定：仅当任务与当前活跃提供商一致时，才检查模型目录不匹配，
    //    避免拿当前提供商目录误判其他提供商的任务。
    for task in scan_for_threads_with_options(sessions_root, info, selected, include_archived) {
        let entry = map.entry(task.thread_id.clone()).or_default();
        let (provider_mismatch, model_mismatch) = evaluate_provider_and_model_mismatch(
            task.provider_mismatch
                .as_deref()
                .or(Some(info.default_provider.as_str())),
            Some(&task.current_model),
            info,
        );
        entry.model_mismatch = model_mismatch;
        entry.provider_mismatch = provider_mismatch;
        entry.can_migrate = task.can_migrate && !task.archived;
        entry.archived |= task.archived;
        entry.title = entry.title.take().or(task.title);
        entry.project = entry.project.take().or(task.project);
    }

    // 2) 遍历全部 rollout 分片，收集图片与血缘校验素材：
    //    优先按 `(owner_id, ref_id)` 隔离，未命中时回退全局索引以兼容跨线程 fork。
    let mut shard_sizes: HashMap<String, u64> = HashMap::new();
    let mut shard_sizes_by_owner: HashMap<(String, String), u64> = HashMap::new();
    let mut links: Vec<(String, String, u64, String, bool)> = Vec::new();
    let mut stack = vec![(sessions_root.to_path_buf(), false)];
    if include_archived {
        let archived_root = crate::codex_paths::archived_sessions_dir(codex_home);
        if archived_root.is_dir() {
            stack.push((archived_root, true));
        }
    }
    while let Some((dir, in_archived)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push((p, in_archived));
                continue;
            }
            if !is_rollout_shard(&p) {
                continue;
            }
            let compressed = is_compressed_shard(&p);
            let meta = extract_thread_meta(&p);
            if let Some(ref_id) = shard_ref_id(&p) {
                if let Ok(size) = shard_uncompressed_len(&p) {
                    if let Some((ref owner, _, _)) = meta {
                        shard_sizes_by_owner
                            .entry((owner.clone(), ref_id.clone()))
                            .or_insert(size);
                    }
                    shard_sizes.entry(ref_id).or_insert(size);
                }
            }
            let Some((thread_id, project, guardian)) = meta else {
                continue;
            };
            if selected.is_some_and(|ids| !ids.contains(&thread_id)) {
                continue;
            }
            if guardian {
                guardian_threads.insert(thread_id.clone());
            }
            if in_archived {
                map.entry(thread_id.clone()).or_default().archived = true;
            }
            if let Some((base_ref, _ord, off)) = read_history_base(&p) {
                links.push((
                    thread_id.clone(),
                    base_ref,
                    off,
                    p.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                    compressed,
                ));
            }
            // `.jsonl.zst` 压缩分片仅做只读诊断，不计入可原地离线瘦身的图片计数。
            if compressed {
                continue;
            }
            let scan = crate::repair::scan_file(&p);
            if scan.image_outputs == 0 {
                continue;
            }
            let entry = map.entry(thread_id).or_default();
            if entry.project.is_none() {
                entry.project = project;
            }
            entry.oversized_images += scan.image_outputs;
        }
    }

    // 2b) 血缘断链检测：沿 history_base 链接复用统一判定，排除缺失父分片与 `.zst` 子分片。
    for (thread_id, parent_ref, offset, shard_name, child_compressed) in links {
        let parent_size = shard_sizes_by_owner
            .get(&(thread_id.clone(), parent_ref.clone()))
            .or_else(|| shard_sizes.get(&parent_ref))
            .copied();
        if is_repairable_lineage_break(child_compressed, offset, parent_size) {
            map.entry(thread_id)
                .or_default()
                .lineage_breaks
                .push(LineageBreak {
                    shard: shard_name,
                    parent_ref,
                    reason: "offset-past-parent".to_string(),
                });
        }
    }

    // 3) 目录失效（全局状态 writable roots）
    for report in scan_stale_roots(codex_home) {
        let entry = map.entry(report.thread_id).or_default();
        entry.stale_roots = report.stale;
    }

    // 合并 + 展示信息 + 过滤无问题任务
    let mut tasks: Vec<UnifiedTask> = map
        .into_iter()
        .filter(|(thread_id, _)| {
            selected.is_none_or(|ids| ids.contains(thread_id))
                && !guardian_threads.contains(thread_id)
                && display.sources.get(thread_id).map(String::as_str)
                    != Some(GUARDIAN_REVIEW_SOURCE)
        })
        .map(|(thread_id, entry)| UnifiedTask {
            title: display.titles.get(&thread_id).cloned().or(entry.title),
            project: display.projects.get(&thread_id).cloned().or(entry.project),
            thread_id,
            model_mismatch: entry.model_mismatch,
            provider_mismatch: entry.provider_mismatch,
            can_migrate: !entry.archived && entry.can_migrate && entry.lineage_breaks.is_empty(),
            archived: entry.archived,
            stale_roots: entry.stale_roots,
            lineage_breaks: entry.lineage_breaks,
            oversized_images: entry
                .oversized_images
                .saturating_sub(crate::config::DEFAULT_IMAGE_SLIM_KEEP_RECENT),
        })
        .filter(UnifiedTask::has_issues)
        .collect();
    tasks.sort_by(|a, b| {
        a.project
            .cmp(&b.project)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.thread_id.cmp(&b.thread_id))
    });
    tasks
}

/// 指定任务（深链 / thread id）扫描（默认不含已归档目录）。
pub fn scan_one(
    codex_home: &Path,
    sessions_root: &Path,
    info: &ModelInfo,
    input: &str,
) -> Option<UnifiedTask> {
    scan_one_with_options(codex_home, sessions_root, info, input, false)
}

/// 指定任务扫描（可选纳入 `archived_sessions` 只读诊断）。
pub fn scan_one_with_options(
    codex_home: &Path,
    sessions_root: &Path,
    info: &ModelInfo,
    input: &str,
    include_archived: bool,
) -> Option<UnifiedTask> {
    let thread_id = crate::repair::parse_thread_id(input);
    scan_selected_with_options(
        codex_home,
        sessions_root,
        info,
        Some(&HashSet::from([thread_id.clone()])),
        include_archived,
    )
    .into_iter()
    .find(|task| task.thread_id == thread_id)
}
