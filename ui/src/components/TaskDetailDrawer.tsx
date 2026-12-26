import { useEffect, useState } from "react";
import type { MigrationTargetOptions, TaskDetail } from "../types";

function formatBytes(bytes: number): string {
  if (bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  const kb = bytes / 1024;
  if (kb < 1024) return `${kb.toFixed(1)} KB`;
  return `${(kb / 1024).toFixed(2)} MB`;
}

function sourceLabel(src: string): string {
  if (src === "guardian_review") return "自动审查";
  if (src === "subagent") return "子任务";
  return "普通";
}

function formatTs(ts: number | null): string {
  if (ts == null) return "—";
  const ms = ts > 1e12 ? ts : ts * 1000;
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return "—";
  return d.toLocaleString("zh-CN", {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

export default function TaskDetailDrawer({
  detail,
  loading,
  error,
  codexRunning,
  actionBusy,
  targetOptions,
  onClose,
  onScanSingle,
  onPreviewSingle,
  onMigrateSingle,
  onRename,
  onArchiveToggle,
  onOpenFolder,
  onRequestDelete,
}: {
  detail: TaskDetail | null;
  loading: boolean;
  error: string | null;
  codexRunning: boolean;
  actionBusy: boolean;
  targetOptions: MigrationTargetOptions | null;
  onClose: () => void;
  onScanSingle: (threadId: string) => void;
  onPreviewSingle: (threadId: string) => void;
  onMigrateSingle: (threadId: string, selectedModel: string | null) => void;
  onRename: (threadId: string, newName: string) => Promise<void>;
  onArchiveToggle: (threadId: string, archive: boolean) => Promise<void>;
  onOpenFolder: (threadId: string) => Promise<void>;
  onRequestDelete: (threadId: string) => void;
}) {
  const [copiedField, setCopiedField] = useState<string | null>(null);
  const [renameOpen, setRenameOpen] = useState(false);
  const [renameValue, setRenameValue] = useState("");
  const [selectedModel, setSelectedModel] = useState<string>("");

  useEffect(() => {
    setRenameOpen(false);
    setRenameValue(detail?.summary.title ?? "");
  }, [detail?.summary.threadId, detail?.summary.title]);

  useEffect(() => {
    setSelectedModel(targetOptions?.defaultModel ?? targetOptions?.candidateModels[0] ?? "");
  }, [targetOptions?.defaultModel, targetOptions?.targetProvider]);

  const copyText = async (field: string, value: string) => {
    try {
      await navigator.clipboard.writeText(value);
      setCopiedField(field);
      setTimeout(() => setCopiedField((cur) => (cur === field ? null : cur)), 1800);
    } catch {
      /* 忽略剪贴板不可用 */
    }
  };

  const s = detail?.summary ?? null;
  const disabledReason = codexRunning ? "Codex 运行中，请先完全退出 Codex" : undefined;

  return (
    <div className="drawer-backdrop" onClick={onClose}>
      <aside
        className="task-drawer"
        role="dialog"
        aria-modal="true"
        aria-label="任务详情"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="drawer-head">
          <div>
            <h3>{s?.title || s?.threadId || "任务详情"}</h3>
            {s && <div className="hint">{s.project || "（无项目）"} · {sourceLabel(s.source)}</div>}
          </div>
          <button onClick={onClose}>关闭</button>
        </div>

        <div className="drawer-body">
          {loading && <p className="hint">正在读取任务详情…</p>}
          {error && <div className="msg err">{error}</div>}
          {s && (
            <>
              <div className="drawer-section">
                <div className="drawer-sec-title">身份与路径</div>
                <dl className="drawer-dl">
                  <dt>线程 ID</dt>
                  <dd className="drawer-copy-line">
                    <code>{s.threadId}</code>
                    <button
                      className="link-btn"
                      onClick={() => void copyText("id", s.threadId)}
                    >
                      {copiedField === "id" ? "已复制" : "复制"}
                    </button>
                  </dd>
                  <dt>深链</dt>
                  <dd className="drawer-copy-line">
                    <code>{`codex://threads/${s.threadId}`}</code>
                    <button
                      className="link-btn"
                      onClick={() => void copyText("link", `codex://threads/${s.threadId}`)}
                    >
                      {copiedField === "link" ? "已复制" : "复制"}
                    </button>
                  </dd>
                  <dt>工作目录</dt>
                  <dd>
                    <span className="mono">{s.cwd || "—"}</span>{" "}
                    {s.cwdExists === true && <span className="pill pill-ok">存在</span>}
                    {s.cwdExists === false && <span className="pill pill-warn">不存在</span>}
                  </dd>
                  <dt>时间</dt>
                  <dd>创建 {formatTs(s.createdAt)} · 更新 {formatTs(s.updatedAt)}</dd>
                </dl>
              </div>

              <div className="drawer-section">
                <div className="drawer-sec-title">模型与分片</div>
                <dl className="drawer-dl">
                  <dt>提供商</dt>
                  <dd>{s.modelProvider || "未知"}</dd>
                  <dt>模型</dt>
                  <dd className="mono">{s.model || "未知"}</dd>
                  <dt>推理强度</dt>
                  <dd>{s.reasoningEffort || "—"}</dd>
                  <dt>分片</dt>
                  <dd>
                    {s.shardFormat} · {s.shardCount} 个分片 · {formatBytes(s.totalBytes)}
                  </dd>
                  <dt>状态</dt>
                  <dd className="drawer-chips">
                    {s.archived && <span className="chip">已归档</span>}
                    {s.hasComplexCheckpoint && (
                      <span className="chip provider-conflict">复杂检查点</span>
                    )}
                    {s.isParentOfOthers && (
                      <span className="chip provider-conflict">被其他任务引用</span>
                    )}
                    {s.providerMismatch && (
                      <span className="chip provider-conflict">提供商冲突</span>
                    )}
                    {s.modelMismatch && <span className="chip">模型不匹配</span>}
                    {s.canMigrate && <span className="pill pill-ok">可迁移</span>}
                  </dd>
                </dl>
                {s.migrateBlockReason && (
                  <p className="hint">迁移说明：{s.migrateBlockReason}</p>
                )}
                {detail && detail.replayError && (
                  <div className="msg err">回放校验：{detail.replayError}</div>
                )}
              </div>

              {detail && detail.shardFiles.length > 0 && (
                <div className="drawer-section">
                  <div className="drawer-sec-title">分片清单 ({detail.shardFiles.length})</div>
                  <div className="drawer-shards">
                    {detail.shardFiles.map((f) => (
                      <div className="drawer-shard-item" key={f.name}>
                        <span className="mono">{f.name}</span>
                        <span className="hint">
                          {f.format} · {formatBytes(f.bytes)}
                          {f.inArchivedDir ? " · 归档目录" : ""}
                        </span>
                      </div>
                    ))}
                  </div>
                </div>
              )}

              {detail && (detail.staleRoots.length > 0 || detail.lineageBreaks.length > 0 || s.oversizedImages > 0) && (
                <div className="drawer-section">
                  <div className="drawer-sec-title">诊断问题</div>
                  {detail.staleRoots.length > 0 && (
                    <div className="hint">失效可写目录：{detail.staleRoots.length} 个</div>
                  )}
                  {detail.lineageBreaks.length > 0 && (
                    <div className="hint">血缘断链：{detail.lineageBreaks.length} 处</div>
                  )}
                  {s.oversizedImages > 0 && (
                    <div className="hint">可瘦身图片：{s.oversizedImages} 张</div>
                  )}
                </div>
              )}

              {targetOptions && (
                <div className="drawer-section">
                  <div className="drawer-sec-title">迁入当前提供商（{targetOptions.targetProvider}）</div>
                  <p className="hint">{targetOptions.sourceNote}</p>
                  {targetOptions.missingKeyWarning && (
                    <div className="msg err">{targetOptions.missingKeyWarning}</div>
                  )}
                  <div className="repair-row">
                    {targetOptions.candidateModels.length > 0 ? (
                      <select
                        className="grow"
                        aria-label="目标模型"
                        value={selectedModel}
                        onChange={(e) => setSelectedModel(e.target.value)}
                      >
                        {targetOptions.candidateModels.map((m) => (
                          <option key={m} value={m}>{m}</option>
                        ))}
                      </select>
                    ) : (
                      <input
                        className="grow"
                        aria-label="目标模型"
                        placeholder="输入兼容的目标模型名"
                        value={selectedModel}
                        onChange={(e) => setSelectedModel(e.target.value)}
                      />
                    )}
                    <button
                      className="primary"
                      disabled={!s.canMigrate || actionBusy}
                      title={!s.canMigrate ? (s.migrateBlockReason ?? "不可迁移") : undefined}
                      onClick={() => onMigrateSingle(s.threadId, selectedModel || null)}
                    >
                      迁入当前提供商
                    </button>
                  </div>
                </div>
              )}

              {renameOpen && (
                <div className="drawer-section">
                  <div className="drawer-sec-title">重命名任务</div>
                  <div className="repair-row">
                    <input
                      className="grow"
                      aria-label="新任务标题"
                      value={renameValue}
                      onChange={(e) => setRenameValue(e.target.value)}
                    />
                    <button
                      className="primary"
                      disabled={actionBusy || codexRunning || !renameValue.trim()}
                      title={disabledReason}
                      onClick={async () => {
                        await onRename(s.threadId, renameValue.trim());
                        setRenameOpen(false);
                      }}
                    >
                      保存
                    </button>
                    <button onClick={() => setRenameOpen(false)}>取消</button>
                  </div>
                </div>
              )}

              <div className="drawer-actions">
                <button disabled={actionBusy} onClick={() => onScanSingle(s.threadId)}>
                  扫描此任务
                </button>
                <button disabled={actionBusy} onClick={() => onPreviewSingle(s.threadId)}>
                  迁移预检
                </button>
                <button disabled={actionBusy} onClick={() => void onOpenFolder(s.threadId)}>
                  打开目录
                </button>
                <button
                  disabled={actionBusy || codexRunning}
                  title={disabledReason}
                  onClick={() => setRenameOpen(true)}
                >
                  重命名
                </button>
                <button
                  disabled={actionBusy || codexRunning}
                  title={disabledReason}
                  onClick={() => void onArchiveToggle(s.threadId, !s.archived)}
                >
                  {s.archived ? "取消归档" : "归档"}
                </button>
                <button
                  className="danger-outline"
                  disabled={actionBusy || codexRunning}
                  title={disabledReason}
                  onClick={() => onRequestDelete(s.threadId)}
                >
                  删除
                </button>
              </div>
              {codexRunning && (
                <p className="hint">Codex 运行中：重命名、归档与删除已禁用，请完全退出 Codex 后再操作。</p>
              )}
            </>
          )}
        </div>
      </aside>
    </div>
  );
}
