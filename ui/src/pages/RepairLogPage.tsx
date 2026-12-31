import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import ProjectGroup from "../components/ProjectGroups";
import { createLogSentinelObserver } from "../repairLogSentinel";
import { groupByProject, resolveHistoryAttribution } from "../projectGrouping";
import type { RepairRecord, TaskSummary } from "../types";

export function shortThreadId(id: string): string {
  return id.length > 16 ? `${id.slice(0, 16)}…` : id;
}

function repairOutcome(record: RepairRecord) {
  if (record.outcome === "done") {
    return { label: record.kinds.migration ? "本地迁移完成" : "修复成功", style: "status-ok" };
  }
  if (record.outcome === "skipped") return { label: "已跳过", style: "status-idle" };
  return { label: "失败", style: "status-err" };
}

function repairKindLabel(r: RepairRecord) {
  const parts: string[] = [];
  if (r.kinds.migration) parts.push("提供商迁移");
  if (r.kinds.model) parts.push("模型");
  if (r.kinds.cwd) parts.push("工作目录修复");
  if (r.kinds.roots) parts.push("目录失效");
  if (r.kinds.lineage) parts.push("血缘断链");
  if (r.kinds.images) parts.push("图片瘦身");
  return parts.join(" · ") || "—";
}

export default function RepairLogPage({
  records,
  query,
  setQuery,
  onDelete,
  onClear,
  loadingMore = false,
  total = null,
  loadError = null,
  onRetryLoad,
  hasMore = false,
  onLoadMore,
}: {
  records: RepairRecord[] | null;
  query: string;
  setQuery: (v: string) => void;
  onDelete: (displayIndex: number) => void;
  onClear: () => void;
  loadingMore?: boolean;
  total?: number | null;
  loadError?: string | null;
  onRetryLoad?: () => void;
  hasMore?: boolean;
  onLoadMore?: () => void;
}) {
  const [collapsedGroups, setCollapsedGroups] = useState<Record<string, boolean>>({});
  const sentinelRef = useRef<HTMLDivElement>(null);
  const supportsIO = typeof IntersectionObserver === "function";

  // 列表底部哨兵接近可视区时预取下一批；回调由 App 单在途去重，hasMore 变 false 或卸载时断开观察
  useEffect(() => {
    if (!hasMore) return;
    return createLogSentinelObserver(sentinelRef.current, onLoadMore) ?? undefined;
  }, [hasMore, onLoadMore]);
  const [currentTasks, setCurrentTasks] = useState<TaskSummary[] | null>(null);

  // 历史文件保持原样；项目归属每次展示时按当前任务索引重新解析。
  useEffect(() => {
    let cancelled = false;
    invoke<{ tasks: TaskSummary[] }>("list_codex_tasks", {
      filter: { includeArchived: true, includeGuardianReview: true },
    })
      .then((res) => {
        if (!cancelled) setCurrentTasks(res.tasks ?? []);
      })
      .catch(() => {
        if (!cancelled) setCurrentTasks(null);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const q = query.trim().toLowerCase();
  const attributed = resolveHistoryAttribution(records, currentTasks)
    .map((item) => ({ ...item, outcome: repairOutcome(item.record), kind: repairKindLabel(item.record) }))
    .filter(({ record: r, project, outcome, kind }) => {
      if (!q) return true;
      return [r.title ?? "", project ?? "", r.threadId, r.outcome, outcome.label, kind, ...r.details]
        .join("\n")
        .toLowerCase()
        .includes(q);
    });

  const orderedGroups = groupByProject(
    attributed,
    (item) => item.project,
    (item) => item.activity,
  );

  return (
    <div className="page-body">
      <div className="page-head">
        <h2>修复记录</h2>
      </div>
      <div className="repair-row">
        <input
          className="grow"
          value={query}
          placeholder="搜索任务名 / 项目 / thread id / 结果…"
          onChange={(e) => setQuery(e.target.value)}
        />
        {records !== null && records.length > 0 && (
          <button title="清空全部修复记录（不可恢复）" onClick={onClear}>
            清空记录
          </button>
        )}
      </div>
      {records === null && !loadError && <p className="hint">读取中…</p>}
      {records === null && loadError && (
        <div className="msg err">
          记录加载失败：{loadError}
          {onRetryLoad && <button className="link-btn" onClick={onRetryLoad}>重试</button>}
        </div>
      )}
      {records !== null && loadError && (
        <div className="msg err">
          后续记录加载失败：{loadError}（已保留当前已加载 {records.length} 条）
          {onRetryLoad && <button className="link-btn" onClick={onRetryLoad}>重试加载</button>}
        </div>
      )}
      {records !== null && records.length === 0 && !loadError && (
        <p className="hint">{hasMore || loadingMore ? "正在加载记录…" : "还没有修复记录。"}</p>
      )}
      {records !== null && records.length > 0 && attributed.length === 0 && (hasMore || loadingMore) && !loadError && (
        <p className="hint">
          {q ? "正在后台加载剩余记录以完成全量搜索…" : "正在加载更多记录…"}（已加载 {records.length}{total != null ? ` / ${total}` : ""} 条）
        </p>
      )}
      {records !== null && records.length > 0 && attributed.length === 0 && !hasMore && !loadingMore && !loadError && (
        <p className="hint">没有匹配的记录。</p>
      )}
      <div className="project-log-groups">
        {orderedGroups.map((group) => (
          <ProjectGroup
            key={group.name}
            name={group.name}
            rows={group.rows}
            getRowId={(item) => String(item.originalIndex)}
            collapsed={Boolean(collapsedGroups[group.name])}
            onToggleCollapsed={() =>
              setCollapsedGroups((prev) => ({ ...prev, [group.name]: !prev[group.name] }))
            }
            showCheckboxes={false}
            renderRow={(item) => {
              const { record: r, originalIndex: i, outcome, kind, projectSource } = item;
              return (
                <div className="card project-record-card" key={`${r.threadId}-${i}`}>
                  <div className="repair-row">
                    <div className="grow">
                      <div className="repair-task-name">
                        {r.title ?? shortThreadId(r.threadId)}
                        {projectSource === "parent" && (
                          <span className="project-inheritance-pill">继承自父任务</span>
                        )}
                      </div>
                      <div className="hint">
                        {r.executedAt} · {kind} · thread {shortThreadId(r.threadId)}
                        {r.elapsedMs != null && ` · 耗时 ${r.elapsedMs} ms`}
                      </div>
                    </div>
                    <span className={`repair-status ${outcome.style}`}>{outcome.label}</span>
                    <button className="link-btn" title="删除这条记录" onClick={() => onDelete(i)}>
                      删除
                    </button>
                  </div>
                  {r.kinds.migration && r.outcome === "done" && (
                    <div className="hint">目标提供商的真实请求需在 Codex 中继续对话验证。</div>
                  )}
                  {r.details.map((d, j) => (
                    <div className="repair-log" key={j}>
                      {d}
                    </div>
                  ))}
                </div>
              );
            }}
          />
        ))}
      </div>
      {records !== null && hasMore && (
        <div className="repair-row">
          <div ref={sentinelRef} style={{ height: 1, flex: 1 }} />
          {!supportsIO && !loadError && onLoadMore && (
            <button onClick={onLoadMore} disabled={loadingMore}>
              加载更多
            </button>
          )}
          {loadingMore && <span className="hint">正在加载…</span>}
        </div>
      )}
    </div>
  );
}
