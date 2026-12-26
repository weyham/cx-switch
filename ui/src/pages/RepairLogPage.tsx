import type { RepairRecord } from "../types";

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
}: {
  records: RepairRecord[] | null;
  query: string;
  setQuery: (v: string) => void;
  onDelete: (displayIndex: number) => void;
  onClear: () => void;
}) {
  const q = query.trim().toLowerCase();
  const filtered = (records ?? [])
    .map((r, i) => ({ r, i, outcome: repairOutcome(r), kind: repairKindLabel(r) }))
    .filter(({ r, outcome, kind }) => {
      if (!q) return true;
      return [r.title ?? "", r.project ?? "", r.threadId, r.outcome, outcome.label, kind, ...r.details]
        .join("\n")
        .toLowerCase()
        .includes(q);
    });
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
      {records === null && <p className="hint">读取中…</p>}
      {records !== null && filtered.length === 0 && (
        <p className="hint">{records.length === 0 ? "还没有修复记录。" : "没有匹配的记录。"}</p>
      )}
      {filtered.map(({ r, i, outcome, kind }) => (
        <div className="card" key={`${r.threadId}-${i}`}>
          <div className="repair-row">
            <div className="grow">
              <div className="repair-task-name">
                {r.project ? `${r.project} › ` : ""}
                {r.title ?? shortThreadId(r.threadId)}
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
      ))}
    </div>
  );
}
