import { useEffect, useRef, useState } from "react";
import type { BatchRepairEntry, BatchRepairSummary } from "../types";
import { shortThreadId } from "../pages/RepairLogPage";

type ResultFilter = "all" | "done" | "failed" | "skipped";

function formatElapsed(ms: number): string {
  if (ms < 1000) return `${ms} ms`;
  return `${(ms / 1000).toFixed(1)}s`;
}

function outcomeLabel(outcome: BatchRepairEntry["outcome"]): string {
  if (outcome === "done") return "成功";
  if (outcome === "failed") return "失败";
  return "跳过";
}

function outcomeBadgeClass(outcome: BatchRepairEntry["outcome"]): string {
  if (outcome === "done") return "rr-badge rr-badge-ok";
  if (outcome === "failed") return "rr-badge rr-badge-err";
  return "rr-badge rr-badge-skip";
}

export default function RepairResultModal({
  summary,
  onClose,
  onOpenLog,
}: {
  summary: BatchRepairSummary;
  onClose: () => void;
  onOpenLog: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [filter, setFilter] = useState<ResultFilter>(
    summary.failed > 0 ? "failed" : "all",
  );

  useEffect(() => {
    const node = dialog.current;
    node?.showModal();
    return () => node?.close();
  }, []);

  const visibleItems =
    filter === "all"
      ? summary.items
      : summary.items.filter((item) => item.outcome === filter);

  const countBy = (target: ResultFilter) =>
    target === "all"
      ? summary.items.length
      : summary.items.filter((item) => item.outcome === target).length;

  return (
    <dialog
      ref={dialog}
      className="modal migration-preview repair-result-modal"
      aria-labelledby="repair-result-title"
      onCancel={onClose}
    >
      <div className="page-head">
        <div>
          <h2 id="repair-result-title">{summary.title || "修复与更改结果"}</h2>
          <p className="hint rr-subtitle">
            {summary.elapsedMs > 0 ? `耗时 ${formatElapsed(summary.elapsedMs)}` : "即时校验结果"}
            {summary.paused || summary.remaining > 0
              ? ` · Codex 已启动或队列暂停，剩余 ${summary.remaining} 项待执行`
              : ""}
          </p>
        </div>
        <button onClick={onClose}>关闭</button>
      </div>

      <div className="rr-summary">
        <span className="rr-badge rr-badge-ok">成功 {summary.done}</span>
        <span className="rr-badge rr-badge-err">失败 {summary.failed}</span>
        <span className="rr-badge rr-badge-skip">跳过 {summary.skipped}</span>
        {summary.remaining > 0 && (
          <span className="rr-badge rr-badge-pending">待执行 {summary.remaining}</span>
        )}
      </div>

      <div className="rr-tabs" role="tablist" aria-label="结果筛选">
        {(
          [
            ["all", "全部"],
            ["done", "成功"],
            ["failed", "失败"],
            ["skipped", "跳过"],
          ] as const
        ).map(([key, label]) => (
          <button
            key={key}
            role="tab"
            aria-selected={filter === key}
            className={`seg-btn ${filter === key ? "active" : ""}`}
            onClick={() => setFilter(key)}
          >
            {label} ({countBy(key)})
          </button>
        ))}
      </div>

      <div className="rr-list">
        {visibleItems.length === 0 ? (
          <p className="hint">当前筛选下无记录。</p>
        ) : (
          visibleItems.map((item, idx) => {
            const label = item.title ?? shortThreadId(item.threadId);
            const heading = item.project ? `${item.project} › ${label}` : label;
            return (
              <div className="rr-item" key={`${item.phase ?? "execute"}-${item.threadId}-${idx}`}>
                <div className="rr-item-head">
                  <span className="rr-item-title">{heading}</span>
                  <div className="rr-item-badges">
                    {item.phase === "enqueue" && (
                      <span className="rr-phase-pill">入队跳过</span>
                    )}
                    <span className={outcomeBadgeClass(item.outcome)}>
                      {outcomeLabel(item.outcome)}
                    </span>
                  </div>
                </div>
                {item.details.length > 0 && (
                  <ul className="rr-details">
                    {item.details.map((line, i) => (
                      <li key={i}>{line}</li>
                    ))}
                  </ul>
                )}
              </div>
            );
          })
        )}
      </div>

      <div className="dialog-actions">
        <button
          onClick={() => {
            onOpenLog();
            onClose();
          }}
        >
          查看修复记录
        </button>
        <button className="primary" onClick={onClose}>
          关闭
        </button>
      </div>
    </dialog>
  );
}
