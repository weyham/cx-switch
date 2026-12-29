//! 任务中心脱敏导出：路径脱敏、JSON 与 CSV 报告序列化。

use super::TaskSummary;
use serde_json::{json, Value};

/// 脱敏路径：剥离宿主绝对前缀，仅保留末尾目录名或相对占位，防止泄漏本机路径。
pub(super) fn redact_path(raw: Option<&str>) -> Option<String> {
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

pub(super) fn csv_escape(value: &str) -> String {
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
