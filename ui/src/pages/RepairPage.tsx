import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import TaskDetailDrawer from "../components/TaskDetailDrawer";
import {
  canMigrateTask,
  hasIndependentRepair,
  type AutoQueueState,
  type AutoRepairResult,
  type BatchItemOutcome,
  type CleanupPolicy,
  type CleanupPreview,
  type CleanupResult,
  type CompatReport,
  type MigrationConfirmation,
  type MigrationPreview,
  type MigrationTargetOptions,
  type PreviewState,
  type RepairProgress,
  type TaskDetail,
  type TaskSummary,
  type UnifiedTask,
} from "../types";
import { shortThreadId } from "./RepairLogPage";

function formatMb(bytes: number): string {
  if (bytes <= 0) return "0 MB";
  const mb = bytes / (1024 * 1024);
  if (mb < 0.01) return "< 0.01 MB";
  return `${mb.toFixed(2)} MB`;
}

function formatSize(bytes: number): string {
  if (bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(0)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

function formatRelativeTime(ts: number | null): string {
  if (ts == null) return "—";
  const ms = ts > 1e12 ? ts : ts * 1000;
  const diffMin = Math.max(0, Math.floor((Date.now() - ms) / 60_000));
  if (diffMin === 0) return "刚刚";
  if (diffMin < 60) return `${diffMin}m 前`;
  const hours = Math.floor(diffMin / 60);
  if (hours < 24) return `${hours}h 前`;
  const days = Math.floor(hours / 24);
  if (days < 30) return `${days}d 前`;
  return new Date(ms).toLocaleDateString("zh-CN", { month: "2-digit", day: "2-digit" });
}

function hasAnyTaskIssue(t: TaskSummary): boolean {
  return (
    t.modelMismatch != null ||
    t.providerMismatch != null ||
    t.staleRootsCount > 0 ||
    t.lineageBreaksCount > 0 ||
    t.oversizedImages > 0
  );
}

type BackupModeChoice = "keep" | "older" | "all";
type TaskViewTab = "active" | "archived" | "all";
type TaskStatusFilter = "all" | "healthy" | "needs_repair" | "provider_conflict" | "complex";

function buildPolicy(mode: BackupModeChoice, keepCount: number, olderDays: number): CleanupPolicy {
  if (mode === "all") return { mode: "keepLatestPerFile", keep: 0 };
  if (mode === "older") return { mode: "olderThanDays", days: Math.max(1, Math.floor(olderDays) || 7) };
  return { mode: "keepLatestPerFile", keep: Math.max(1, Math.floor(keepCount) || 1) };
}

function BackupCleanupCard({ disabled }: { disabled: boolean }) {
  const [mode, setMode] = useState<BackupModeChoice>("keep");
  const [keepCount, setKeepCount] = useState(1);
  const [olderDays, setOlderDays] = useState(7);
  const [preview, setPreview] = useState<CleanupPreview | null>(null);
  const [loading, setLoading] = useState(false);
  const [cleaning, setCleaning] = useState(false);
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [feedback, setFeedback] = useState<string | null>(null);

  const policy = buildPolicy(mode, keepCount, olderDays);
  const policyKey = JSON.stringify(policy);

  const refresh = async (p: CleanupPolicy) => {
    setLoading(true);
    setError(null);
    try {
      const res = await invoke<CleanupPreview>("scan_repair_backups", { policy: p });
      setPreview(res);
    } catch (e) {
      setError(`${e}`);
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void refresh(buildPolicy(mode, keepCount, olderDays));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [policyKey]);

  const handleConfirmCleanup = async () => {
    setConfirmOpen(false);
    setCleaning(true);
    setError(null);
    setFeedback(null);
    try {
      const res = await invoke<CleanupResult>("cleanup_repair_backups", { policy });
      const failNote = res.failed.length > 0 ? `，失败 ${res.failed.length} 份` : "";
      setFeedback(`已清理 ${res.deletedCount} 份备份，释放 ${formatMb(res.freedBytes)}${failNote}。`);
      await refresh(policy);
    } catch (e) {
      setError(`${e}`);
    } finally {
      setCleaning(false);
    }
  };

  const totalCount = preview?.totalCount ?? 0;
  const totalBytes = preview?.totalBytes ?? 0;
  const matchCount = preview?.matchCount ?? 0;
  const matchBytes = preview?.matchBytes ?? 0;
  const canClean = !disabled && !loading && !cleaning && totalCount > 0 && matchCount > 0;

  return (
    <div className="card">
      <div className="card-title repair-queue-title">
        历史备份
        <button className="link-btn" disabled={loading || cleaning} onClick={() => void refresh(policy)}>
          {loading ? "扫描中…" : "重新扫描"}
        </button>
      </div>
      <p className="hint">
        仅管理 Codex Switch 生成的迁移、图片瘦身与投影备份（不触碰 config.toml 备份或外部插件目录）。
      </p>
      <div className="repair-row">
        <span className="grow">
          当前共 <strong>{totalCount}</strong> 份 · <strong>{formatMb(totalBytes)}</strong>
          {preview && (
            <span className="hint">
              {` · 按当前策略将清理 ${matchCount} 份（释放 ${formatMb(matchBytes)}）`}
            </span>
          )}
        </span>
      </div>
      <div className="repair-row">
        <select
          aria-label="备份清理策略"
          value={mode}
          disabled={cleaning}
          onChange={(e) => setMode(e.target.value as BackupModeChoice)}
        >
          <option value="keep">保留最近 N 份（按原文件）</option>
          <option value="older">早于 N 天</option>
          <option value="all">全部清理</option>
        </select>
        {mode === "keep" && (
          <input
            type="number"
            className="num-input"
            min={1}
            aria-label="保留份数"
            value={keepCount}
            disabled={cleaning}
            onChange={(e) => setKeepCount(Math.max(1, Number(e.target.value) || 1))}
          />
        )}
        {mode === "older" && (
          <input
            type="number"
            className="num-input"
            min={1}
            aria-label="保留天数"
            value={olderDays}
            disabled={cleaning}
            onChange={(e) => setOlderDays(Math.max(1, Number(e.target.value) || 7))}
          />
        )}
        <button
          className="danger-outline"
          disabled={!canClean}
          onClick={() => setConfirmOpen(true)}
        >
          {cleaning ? "清理中…" : "清理"}
        </button>
      </div>
      {feedback && <div className="msg ok">{feedback}</div>}
      {error && <div className="msg err">{error}</div>}
      {confirmOpen && (
        <MigrationDialog title="确认清理历史备份" titleId="backup-cleanup-title" onClose={() => setConfirmOpen(false)}>
          <p>
            将删除 <strong>{matchCount}</strong> 份 Codex Switch 历史备份，释放约{" "}
            <strong>{formatMb(matchBytes)}</strong>。
          </p>
          <p className="msg err" role="alert">删除后不可恢复，仅删除 Codex Switch 白名单备份文件。</p>
          <div className="dialog-actions">
            <button onClick={() => setConfirmOpen(false)}>取消</button>
            <button className="primary" onClick={() => void handleConfirmCleanup()}>
              确认删除
            </button>
          </div>
        </MigrationDialog>
      )}
    </div>
  );
}

function AutoRepairSection({
  state,
  error,
  result,
  previewing,
  onCancel,
  onExecute,
  onOpenLog,
}: {
  state: AutoQueueState | null;
  error: string | null;
  result: AutoRepairResult | null;
  previewing: boolean;
  onCancel: (threadId: string) => void;
  onExecute: () => void;
  onOpenLog: () => void;
}) {
  const queue = state?.queue ?? null;
  const pending = queue?.items.filter((i) => i.status === "pending") ?? [];
  const pendingMigrations = pending.filter((item) => item.migrationFrom).length;
  const codexRunning = state?.codex_running ?? false;
  const executing = state?.executing ?? false;
  const [expandedOverride, setExpandedOverride] = useState<boolean | null>(null);
  const expanded = expandedOverride ?? pending.length <= 5;
  const setExpanded = (v: boolean) => setExpandedOverride(v);
  return (
    <div className="card">
      <div className="card-title repair-queue-title">
        队列与迁移
        <button className="link-btn" onClick={onOpenLog}>
          查看修复记录 →
        </button>
      </div>
      <p className="hint">
        切换模型或供应商时不再自动扫描或入队。请在下方手动扫描并勾选任务入队；
        排队任务会在 Codex 完全退出后执行，执行前可取消。
        {queue?.targetModel ? ` 当前目标模型：${queue.targetModel}` : ""}
      </p>
      {pending.length > 0 && (
        <div className="repair-result">
          <div className="repair-file">
            <div className="repair-file-path">
              待执行 {pending.length} 个任务
              {pendingMigrations > 0 && ` · 含 ${pendingMigrations} 个供应商迁移`}
            </div>
            <div className="repair-file-meta">
              Codex 完全退出后执行
              <button className="link-btn" onClick={() => setExpanded(!expanded)}>
                {expanded ? "收起" : "展开详情"}
              </button>
            </div>
          </div>
          {pendingMigrations > 0 && (
            <p className="hint">迁移前会备份。迁移后继续对话时，任务历史会发送给 {queue?.targetProvider || "目标供应商"}。</p>
          )}
          {expanded &&
            pending.map((item) => (
              <div className="repair-file" key={item.threadId}>
                <div className="repair-file-path">
                  {item.project ? `${item.project} › ` : ""}
                  {item.title ?? shortThreadId(item.threadId)}
                </div>
                <div className="repair-file-meta">
                  {item.migrationFrom
                    ? `供应商迁移：${item.migrationFrom} → ${queue?.targetProvider || "目标供应商"}`
                    : "待执行"}
                  <button className="link-btn" disabled={executing} onClick={() => onCancel(item.threadId)}>
                    取消
                  </button>
                </div>
              </div>
            ))}
        </div>
      )}
      {pending.length === 0 && <p className="hint">当前没有排队任务。</p>}
      <p className="hint" role="status">
        {result && `本轮成功 ${result.done} · 失败 ${result.failed} · 已跳过 ${result.skipped ?? 0}。`}
        详情见「修复记录」。
      </p>
      {error && <div className="msg err">{error}</div>}
      {pending.length > 0 && (
        <div className="repair-row">
          <button
            className="primary"
            disabled={codexRunning || executing || previewing || state?.recovery_required}
            onClick={onExecute}
          >
            {executing ? "执行中…" : pendingMigrations > 0
              ? `执行队列 (${pending.length})`
              : `立即修复 (${pending.length})`}
          </button>
          {codexRunning && !state?.recovery_required && <span className="hint">Codex 正在运行，退出后自动执行</span>}
        </div>
      )}
    </div>
  );
}

function MigrationDialog({
  title,
  titleId,
  children,
  onClose,
}: {
  title: string;
  titleId: string;
  children: ReactNode;
  onClose: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const node = dialog.current;
    node?.showModal();
    return () => node?.close();
  }, []);

  return (
    <dialog
      ref={dialog}
      className="modal migration-preview"
      aria-labelledby={titleId}
      onCancel={onClose}
    >
      <div className="page-head">
        <h2 id={titleId}>{title}</h2>
        <button onClick={onClose}>关闭</button>
      </div>
      {children}
    </dialog>
  );
}

function MigrationDetails({ result }: { result: MigrationPreview }) {
  const { replay, replayError, cwdMissing } = result;
  const missingContext = !replay || replay.shards === 0 || replay.messages === 0;
  const targetsOpenAi = result.targetProvider.trim().toLowerCase() === "openai";
  return (
    <>
      {result.migrationError && (
        <div className="msg err" role="alert">暂无法迁移。{result.migrationError}</div>
      )}
      <div className="card">
        <div className="card-title">本地检查</div>
        <dl>
          <dt>供应商</dt>
          <dd>{result.currentProvider || "未知"} → {result.targetProvider || "未知"}</dd>
          <dt>模型</dt>
          <dd>{result.currentModel || "未知"} → {result.targetModel || "未知"}</dd>
          <dt>工作目录</dt>
          <dd className={cwdMissing ? "status-err" : undefined}>
            {cwdMissing == null ? "无法确认" : cwdMissing ? "不存在" : "存在"}
          </dd>
          <dt>失效可写目录</dt>
          <dd className={result.staleRoots > 0 ? "status-err" : undefined}>{result.staleRoots} 个</dd>
        </dl>
        {result.providerConflict && (
          <div className="msg status-queue">当前供应商与目标不同。可在下方扫描迁移资格。</div>
        )}
      </div>
      <div className="card">
        <div className="card-title">会话上下文</div>
        {replayError ? (
          <p className="status-err">无法完整检查会话上下文。{replayError}。</p>
        ) : missingContext && (
          <p className="status-queue">缺少会话上下文，无法完整检查。</p>
        )}
        {replay && (
          <>
            <dl>
              <dt>会话</dt>
              <dd>{replay.shards} 个分片 · {replay.messages} 条消息</dd>
              <dt>推理</dt>
              <dd>内容非空 {replay.reasoningContent} 条 · 加密 {replay.encryptedReasoning} 条</dd>
              <dt>工具调用</dt>
              <dd>已配对 {replay.completeToolPairs} 对 · 不完整 {replay.incompleteTools} 项</dd>
            </dl>
            {targetsOpenAi && replay.reasoningContent > 0 && (
              <p className="status-queue">
                兼容风险：OpenAI 可能不接受非空的 reasoning.content，尚未通过请求验证。
              </p>
            )}
            {replay.encryptedReasoning > 0 && (
              <p className="hint">加密推理需复核目标供应商能否读取。</p>
            )}
            {(replay.completeToolPairs > 0 || replay.incompleteTools > 0) && (
              <p className="hint">工具调用与结果的配对情况需复核。</p>
            )}
          </>
        )}
      </div>
    </>
  );
}

export default function RepairPage({
  autoQueue,
  autoQueueError,
  onAutoCancel,
  onAutoExecute,
  onOpenLog,
  input,
  setInput,
  preview,
  onPreview,
  onClosePreview,
  tasks,
  selected,
  selectableIds,
  busy,
  error,
  scannedAt,
  defaultModel,
  defaultProvider,
  onScan,
  includeArchived,
  setIncludeArchived,
  onToggle,
  onToggleAll,
  onRepair,
  repairUnavailable,
  migrationCount,
  migrationConfirmation,
  migrationConfirmEnabled,
  onConfirmMigration,
  onCancelMigration,
  scanning,
  repairProgress,
  repairResult,
  compatReport,
  compatBusy,
  compatCopied,
  onRunCompatCheck,
  onCopyCompatSummary,
}: {
  autoQueue: AutoQueueState | null;
  autoQueueError: string | null;
  onAutoCancel: (threadId: string) => void;
  onAutoExecute: () => void;
  onOpenLog: () => void;
  input: string;
  setInput: (v: string) => void;
  preview: PreviewState;
  onPreview: () => void;
  onClosePreview: () => void;
  tasks: UnifiedTask[] | null;
  selected: ReadonlySet<string>;
  selectableIds: ReadonlySet<string>;
  busy: boolean;
  error: string | null;
  scannedAt: string | null;
  defaultModel: string | null;
  defaultProvider: string | null;
  onScan: (single: boolean) => void;
  includeArchived: boolean;
  setIncludeArchived: (v: boolean) => void;
  onToggle: (threadId: string) => void;
  onToggleAll: () => void;
  onRepair: () => void;
  repairUnavailable: boolean;
  migrationCount: number;
  migrationConfirmation: MigrationConfirmation | null;
  migrationConfirmEnabled: boolean;
  onConfirmMigration: () => void;
  onCancelMigration: () => void;
  scanning: boolean;
  repairProgress: RepairProgress | null;
  repairResult: AutoRepairResult | null;
  compatReport: CompatReport | null;
  compatBusy: boolean;
  compatCopied: boolean;
  onRunCompatCheck: () => void;
  onCopyCompatSummary: () => void;
}) {
  const codexRunning = autoQueue?.codex_running ?? false;
  const queueItems = autoQueue?.queue?.items ?? [];
  const queuedIds = new Set(queueItems.filter((i) => i.status === "pending").map((i) => i.threadId));
  const pendingCount = queuedIds.size;

  // ---------- 任务中心盘点状态 ----------
  const [viewTab, setViewTab] = useState<TaskViewTab>("active");
  const [showGuardian, setShowGuardian] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [providerFilter, setProviderFilter] = useState("all");
  const [statusFilter, setStatusFilter] = useState<TaskStatusFilter>("all");
  const [inventory, setInventory] = useState<TaskSummary[] | null>(null);
  const [invLoading, setInvLoading] = useState(false);
  const [invError, setInvError] = useState<string | null>(null);
  const [invSelected, setInvSelected] = useState<string[]>([]);
  const [collapsedGroups, setCollapsedGroups] = useState<Record<string, boolean>>({});
  const [targetOptions, setTargetOptions] = useState<MigrationTargetOptions | null>(null);
  const [actionBusy, setActionBusy] = useState(false);
  const [batchMessage, setBatchMessage] = useState<{ kind: "ok" | "err"; text: string } | null>(null);
  const [deleteTargetIds, setDeleteTargetIds] = useState<string[] | null>(null);
  const [backupBeforeDelete, setBackupBeforeDelete] = useState(false);
  const [showQueuePanel, setShowQueuePanel] = useState(true);
  const [showBackupPanel, setShowBackupPanel] = useState(false);

  // ---------- 任务详情抽屉 ----------
  const [detailOpenId, setDetailOpenId] = useState<string | null>(null);
  const [detailData, setDetailData] = useState<TaskDetail | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);

  const loadInventory = useCallback(async () => {
    setInvLoading(true);
    setInvError(null);
    try {
      const res = await invoke<{ tasks: TaskSummary[]; codex_running: boolean }>("list_codex_tasks", {
        filter: {
          includeArchived: viewTab !== "active",
          includeGuardianReview: showGuardian,
        },
      });
      setInventory(res.tasks ?? []);
    } catch (e) {
      setInvError(`${e}`);
    } finally {
      setInvLoading(false);
    }
  }, [viewTab, showGuardian]);

  const loadTargetOptions = useCallback(async () => {
    try {
      const opts = await invoke<MigrationTargetOptions>("get_migration_target_options");
      setTargetOptions(opts);
    } catch {
      /* 忽略旧版或测试环境缺失命令 */
    }
  }, []);

  useEffect(() => {
    void loadInventory();
  }, [loadInventory]);

  useEffect(() => {
    void loadTargetOptions();
  }, [loadTargetOptions]);

  const openDetail = async (threadId: string) => {
    setDetailOpenId(threadId);
    setDetailLoading(true);
    setDetailError(null);
    setDetailData(null);
    try {
      const detail = await invoke<TaskDetail>("get_codex_task_detail", { threadId });
      setDetailData(detail);
    } catch (e) {
      setDetailError(`${e}`);
    } finally {
      setDetailLoading(false);
    }
  };

  const runManageAction = async (
    action: "archive" | "unarchive" | "delete" | "rename",
    threadIds: string[],
    newName?: string,
    doBackup?: boolean,
  ) => {
    setActionBusy(true);
    setBatchMessage(null);
    try {
      const res = await invoke<{ outcomes: BatchItemOutcome[] }>("manage_codex_tasks", {
        action,
        threadIds,
        newName: newName ?? null,
        backupBeforeDelete: doBackup ?? false,
      });
      const outcomes = res.outcomes ?? [];
      const done = outcomes.filter((o) => o.status === "done").length;
      const failed = outcomes.filter((o) => o.status === "failed").length;
      const aborted = outcomes.filter((o) => o.status === "aborted").length;
      const firstErr = outcomes.find((o) => o.error)?.error;
      const label =
        action === "archive"
          ? "归档"
          : action === "unarchive"
            ? "取消归档"
            : action === "delete"
              ? "删除"
              : "重命名";
      setBatchMessage({
        kind: failed > 0 || aborted > 0 ? "err" : "ok",
        text: `${label}完成：成功 ${done} · 失败 ${failed} · 中止 ${aborted}${firstErr ? `（${firstErr}）` : ""}`,
      });
      if (action === "delete") {
        setInvSelected((ids) => ids.filter((id) => !threadIds.includes(id)));
        if (detailOpenId && threadIds.includes(detailOpenId)) {
          setDetailOpenId(null);
        }
      }
      await loadInventory();
      if (detailOpenId && !(action === "delete" && threadIds.includes(detailOpenId))) {
        void openDetail(detailOpenId);
      }
    } catch (e) {
      setBatchMessage({ kind: "err", text: `${e}` });
    } finally {
      setActionBusy(false);
    }
  };

  const handleExportReport = async (format: "json" | "csv") => {
    setBatchMessage(null);
    try {
      const saved = await invoke<string | null>("export_tasks_report", {
        format,
        filter: {
          includeArchived: viewTab !== "active",
          includeGuardianReview: showGuardian,
          query: searchQuery.trim() || null,
          provider: providerFilter === "all" ? null : providerFilter,
        },
      });
      if (saved) {
        setBatchMessage({ kind: "ok", text: `脱敏报告已导出（${format.toUpperCase()}）。` });
      }
    } catch (e) {
      setBatchMessage({ kind: "err", text: `导出失败：${e}` });
    }
  };

  const handleOpenFolder = async (threadId: string) => {
    try {
      await invoke("open_task_folder", { threadId });
    } catch (e) {
      setDetailError(`${e}`);
    }
  };

  // ---------- 过滤与按项目分组 ----------
  const providerSet = new Set<string>();
  for (const t of inventory ?? []) {
    if (t.modelProvider) providerSet.add(t.modelProvider);
  }
  const providers = [...providerSet].sort();

  const filteredInventory = (inventory ?? []).filter((t) => {
    if (viewTab === "active" && t.archived) return false;
    if (viewTab === "archived" && !t.archived) return false;
    if (providerFilter !== "all" && t.modelProvider !== providerFilter) return false;
    if (statusFilter === "healthy" && (hasAnyTaskIssue(t) || t.hasComplexCheckpoint)) return false;
    if (statusFilter === "needs_repair" && !hasAnyTaskIssue(t)) return false;
    if (statusFilter === "provider_conflict" && !t.providerMismatch) return false;
    if (statusFilter === "complex" && !t.hasComplexCheckpoint) return false;
    const q = searchQuery.trim().toLowerCase();
    if (q) {
      const hay = [t.threadId, t.title, t.project, t.cwd, t.model, t.modelProvider]
        .filter(Boolean)
        .join(" ")
        .toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });

  const invGroups: { project: string; rows: TaskSummary[] }[] = [];
  for (const t of filteredInventory) {
    const key = t.project ?? "（无项目）";
    const found = invGroups.find((g) => g.project === key);
    if (found) found.rows.push(t);
    else invGroups.push({ project: key, rows: [t] });
  }

  const invSelectedSet = new Set(invSelected.filter((id) => filteredInventory.some((t) => t.threadId === id)));
  const selectedTasks = filteredInventory.filter((t) => invSelectedSet.has(t.threadId));
  const deleteTargets = (inventory ?? []).filter((t) => deleteTargetIds?.includes(t.threadId));

  const toggleInvTask = (id: string) => {
    setInvSelected((prev) => (prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id]));
  };

  const toggleInvGroup = (rows: TaskSummary[]) => {
    const ids = rows.map((r) => r.threadId);
    const allIn = ids.every((id) => invSelectedSet.has(id));
    if (allIn) {
      setInvSelected((prev) => prev.filter((id) => !ids.includes(id)));
    } else {
      setInvSelected((prev) => [...new Set([...prev, ...ids])]);
    }
  };

  // ---------- 统一扫描结果分组 ----------
  const groups = (tasks ?? []).reduce<{ project: string; rows: UnifiedTask[] }[]>((acc, t) => {
    const key = t.project ?? "（无项目）";
    const found = acc.find((g) => g.project === key);
    if (found) {
      found.rows.push(t);
    } else {
      acc.push({ project: key, rows: [t] });
    }
    return acc;
  }, []);
  const allChecked = selectableIds.size > 0 && selected.size === selectableIds.size;
  const previewing = preview === "loading";
  const codexDisabledTitle = codexRunning ? "Codex 运行中，请先完全退出 Codex" : undefined;

  return (
    <div className="page-body tc-page">
      <div className="page-head">
        <div>
          <h2>任务中心</h2>
          <p className="page-subtitle">只读盘点本地任务，通过官方 app-server 管理归档 / 重命名 / 删除，并执行按需修复与迁移</p>
        </div>
        <div className="tc-top-aux">
          <button
            className="secondary-subtle"
            onClick={() => setShowQueuePanel((v) => !v)}
          >
            队列 ({pendingCount})
          </button>
          <button
            className="secondary-subtle"
            onClick={() => setShowBackupPanel((v) => !v)}
          >
            历史备份
          </button>
          <button className="secondary-subtle" onClick={onOpenLog}>
            修复记录 →
          </button>
        </div>
      </div>

      {compatReport && compatReport.drift_count > 0 && (
        <div className="repair-banner warn" role="status">
          <div className="repair-banner-text">
            <strong>检测到 {compatReport.drift_count} 项 Codex 结构变化（Codex {compatReport.codex_version}）</strong>
            <span>离线修复已按安全边界保护，可前往「关于」查看详情或复制脱敏摘要。</span>
          </div>
          <div className="repair-row">
            <button disabled={compatBusy} onClick={onCopyCompatSummary}>
              {compatCopied ? "已复制" : "复制脱敏摘要"}
            </button>
            <button disabled={compatBusy} onClick={onRunCompatCheck}>
              {compatBusy ? "重检中…" : "重检"}
            </button>
          </div>
        </div>
      )}

      {scanning && (
        <div className="modal-overlay">
          <div className="modal-card">
            <div className="modal-title">正在扫描任务…</div>
            <div className="progress-track">
              <div className="progress-bar indeterminate" />
            </div>
            <div className="hint">遍历全部 rollout 分片，数量多时需要十几秒</div>
          </div>
        </div>
      )}

      {repairProgress && (
        <div className="modal-overlay">
          <div className="modal-card">
            <div className="modal-title">
              已处理 {repairProgress.settled} / {repairProgress.total}
            </div>
            <div className="progress-track">
              <div
                className="progress-bar"
                style={{
                  width: `${repairProgress.total === 0 ? 0 : Math.round((repairProgress.settled / repairProgress.total) * 100)}%`,
                }}
              />
            </div>
            <div className="hint">
              {repairProgress.skipped ? "本项已跳过，原因见「修复记录」。" : "执行详情见「修复记录」。"}
              {repairProgress.elapsedMs != null && ` 本项耗时 ${repairProgress.elapsedMs} ms。`}
            </div>
          </div>
        </div>
      )}

      <div className={`repair-banner ${codexRunning || autoQueue?.recovery_required ? "warn" : "ok"}`}>
        <div className="repair-banner-text">
          <strong>{autoQueue?.recovery_required ? "迁移中断，修复已暂停" : codexRunning ? "Codex 正在运行" : "Codex 未运行"}</strong>
          <span>{autoQueue?.recovery_required ? "请先核对迁移记录和相邻备份，确认恢复后再继续。" : codexRunning ? "修复将进入队列，Codex 退出后自动执行；任务归档/删除/重命名已禁用" : "可以立即执行修复、迁移或官方任务管理操作"}</span>
        </div>
      </div>

      {showQueuePanel && (
        <AutoRepairSection
          state={autoQueue}
          error={autoQueueError}
          result={repairResult}
          previewing={previewing}
          onCancel={onAutoCancel}
          onExecute={onAutoExecute}
          onOpenLog={onOpenLog}
        />
      )}

      {showBackupPanel && <BackupCleanupCard disabled={Boolean(autoQueue?.executing)} />}

      {/* ---------- 任务中心只读盘点与官方管理 ---------- */}
      <section className="card tc-card">
        <div className="tc-toolbar-top">
          <div className="segmented" role="tablist" aria-label="任务视图">
            {(
              [
                ["active", "活跃任务"],
                ["archived", "已归档"],
                ["all", "全部"],
              ] as [TaskViewTab, string][]
            ).map(([k, label]) => (
              <button
                key={k}
                role="tab"
                aria-selected={viewTab === k}
                className={`seg-btn ${viewTab === k ? "active" : ""}`}
                onClick={() => setViewTab(k)}
              >
                {label}
              </button>
            ))}
          </div>
          <label className="inline-check compact-toggle">
            <input
              type="checkbox"
              aria-label="显示自动审查"
              checked={showGuardian}
              onChange={(e) => setShowGuardian(e.target.checked)}
            />
            <span>显示自动审查</span>
          </label>
          <div className="tc-toolbar-right">
            <button disabled={invLoading} onClick={() => void loadInventory()}>
              {invLoading ? "读取中…" : "刷新列表"}
            </button>
            <button onClick={() => void handleExportReport("json")}>导出 JSON</button>
            <button onClick={() => void handleExportReport("csv")}>导出 CSV</button>
          </div>
        </div>

        <div className="tc-filters">
          <input
            className="grow"
            placeholder="搜索标题 / ID / 项目 / cwd / 模型"
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
          />
          <select
            aria-label="供应商筛选"
            value={providerFilter}
            onChange={(e) => setProviderFilter(e.target.value)}
          >
            <option value="all">全部供应商</option>
            {providers.map((p) => (
              <option key={p} value={p}>{p}</option>
            ))}
          </select>
          <select
            aria-label="状态筛选"
            value={statusFilter}
            onChange={(e) => setStatusFilter(e.target.value as TaskStatusFilter)}
          >
            <option value="all">全部状态</option>
            <option value="healthy">正常</option>
            <option value="needs_repair">有可修复项</option>
            <option value="provider_conflict">供应商冲突</option>
            <option value="complex">复杂检查点</option>
          </select>
        </div>

        {invSelectedSet.size > 0 && (
          <div className="tc-batch-bar">
            <span>已选 <strong>{invSelectedSet.size}</strong> 项</span>
            <div className="tc-batch-actions">
              <button onClick={() => void handleExportReport("json")}>导出报告</button>
              <button
                disabled={actionBusy || codexRunning}
                title={codexDisabledTitle}
                onClick={() => void runManageAction("archive", [...invSelectedSet])}
              >
                批量归档
              </button>
              <button
                disabled={actionBusy || codexRunning}
                title={codexDisabledTitle}
                onClick={() => void runManageAction("unarchive", [...invSelectedSet])}
              >
                批量取消归档
              </button>
              <button
                className="danger-outline"
                disabled={actionBusy || codexRunning}
                title={codexDisabledTitle}
                onClick={() => {
                  setBackupBeforeDelete(false);
                  setDeleteTargetIds([...invSelectedSet]);
                }}
              >
                批量删除
              </button>
            </div>
          </div>
        )}

        {batchMessage && <div className={`msg ${batchMessage.kind}`}>{batchMessage.text}</div>}
        {invError && <div className="msg err">{invError}</div>}

        {inventory !== null && filteredInventory.length === 0 ? (
          <p className="hint tc-empty">当前筛选条件下没有匹配的任务。</p>
        ) : (
          <div className="tc-groups">
            {invGroups.map((g) => {
              const collapsed = Boolean(collapsedGroups[g.project]);
              const groupIssueCount = g.rows.filter(hasAnyTaskIssue).length;
              const allInGroup = g.rows.every((r) => invSelectedSet.has(r.threadId));
              return (
                <div className="tc-group" key={g.project}>
                  <div className="tc-group-head">
                    <input
                      type="checkbox"
                      aria-label={`全选项目 ${g.project}`}
                      checked={allInGroup}
                      onChange={() => toggleInvGroup(g.rows)}
                    />
                    <button
                      className="tc-group-toggle"
                      onClick={() =>
                        setCollapsedGroups((prev) => ({ ...prev, [g.project]: !collapsed }))
                      }
                    >
                      <span>{collapsed ? "▸" : "▾"}</span>
                      <strong>{g.project}</strong>
                    </button>
                    <span className="hint">
                      {g.rows.length} 个任务
                      {groupIssueCount > 0 ? ` · ${groupIssueCount} 个有待修复/冲突项` : ""}
                    </span>
                  </div>
                  {!collapsed && (
                    <div className="tc-group-rows">
                      {g.rows.map((t) => {
                        const queued = queuedIds.has(t.threadId);
                        return (
                          <div className="tc-row" key={t.threadId}>
                            <input
                              type="checkbox"
                              aria-label={`选择任务 ${t.title ?? shortThreadId(t.threadId)}`}
                              checked={invSelectedSet.has(t.threadId)}
                              onChange={() => toggleInvTask(t.threadId)}
                            />
                            <div className="tc-row-main" onClick={() => void openDetail(t.threadId)}>
                              <div className="tc-row-title-line">
                                <span className="repair-task-name">{t.title ?? shortThreadId(t.threadId)}</span>
                                {t.modelProvider && <span className="pill">{t.modelProvider}</span>}
                                {t.model && <code className="tc-model">{t.model}</code>}
                              </div>
                              <div className="tc-row-meta">
                                <span>{t.shardFormat}</span>
                                <span>{formatSize(t.totalBytes)}</span>
                                <span>{formatRelativeTime(t.updatedAt)}</span>
                                {t.archived && <span className="chip">已归档</span>}
                                {t.providerMismatch && (
                                  <span className="chip provider-conflict">供应商冲突</span>
                                )}
                                {t.modelMismatch && <span className="chip">模型不匹配</span>}
                                {t.hasComplexCheckpoint && (
                                  <span className="chip provider-conflict">复杂检查点</span>
                                )}
                                {t.isParentOfOthers && (
                                  <span className="chip provider-conflict">被其他任务引用</span>
                                )}
                                {queued && <span className="status-queue">排队中</span>}
                              </div>
                            </div>
                            <div className="tc-row-actions">
                              <button className="usage-mini-btn" onClick={() => void openDetail(t.threadId)}>
                                详情
                              </button>
                              <button
                                className="usage-mini-btn secondary-subtle"
                                disabled={busy || previewing}
                                onClick={() => {
                                  setInput(t.threadId);
                                  onScan(true);
                                }}
                              >
                                扫描
                              </button>
                            </div>
                          </div>
                        );
                      })}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}
      </section>

      {/* ---------- 原有深度扫描与入队修复 ---------- */}
      <div className="card">
        <div className="card-title">扫描范围</div>
        <div className="repair-row repair-single">
          <input
            className="grow"
            value={input}
            placeholder="粘贴任务深链 codex://threads/… 或任务 ID"
            onChange={(e) => setInput(e.target.value)}
          />
          <button disabled={busy || previewing || !input.trim()} onClick={() => onScan(true)}>
            扫描此任务
          </button>
          <button
            disabled={busy || previewing || autoQueue?.executing || !!repairProgress || !input.trim()}
            onClick={onPreview}
            aria-haspopup="dialog"
          >
            {previewing ? "预检中…" : "迁移预检"}
          </button>
        </div>
        {preview && preview !== "loading" && (
          <MigrationDialog title="迁移预检" titleId="migration-title" onClose={onClosePreview}>
            <p className="hint">仅在本地只读检查，未向供应商发送请求，也未迁移任务。</p>
            {preview === "error" ? (
              <div className="msg err" role="alert">无法完成预检。请检查任务 ID 或深链，确认本地任务可用后重试。</div>
            ) : (
              <MigrationDetails result={preview} />
            )}
          </MigrationDialog>
        )}
        <div className="repair-divider">
          <span>或</span>
        </div>
        <div className="repair-row">
          <button disabled={busy || previewing} onClick={() => onScan(false)}>
            {busy ? "处理中…" : "扫描全部任务"}
          </button>
          <label className="inline-check">
            <input
              type="checkbox"
              aria-label="包含已归档任务"
              checked={includeArchived}
              disabled={busy || previewing}
              onChange={(e) => setIncludeArchived(e.target.checked)}
            />
            <span>包含已归档任务（只读诊断）</span>
          </label>
        </div>
      </div>

      {error && <div className="msg err">{error}</div>}

      {tasks !== null && tasks.length === 0 && (
        <div className="card">
          <div className="msg ok">没有待修复的问题{scannedAt ? `（上次扫描 ${scannedAt}）` : ""}</div>
        </div>
      )}

      {tasks !== null && tasks.length > 0 && (
        <div className="card">
          <div className="repair-row">
            <label className="repair-check">
              <input
                type="checkbox"
                checked={allChecked}
                disabled={busy || selectableIds.size === 0}
                onChange={onToggleAll}
              /> 全选
            </label>
            <span className="hint grow">
              已选 {selected.size} / {selectableIds.size} 个可修复任务
              {defaultModel && tasks.some((t) => t.modelMismatch != null && t.providerMismatch == null)
                ? ` · 目标模型 ${defaultModel}` : ""}
            </span>
            <button
              className="primary"
              disabled={repairUnavailable || selected.size === 0}
              aria-haspopup={migrationCount > 0 ? "dialog" : undefined}
              onClick={onRepair}
            >
              {migrationCount > 0 ? `提交所选（含 ${migrationCount} 个迁移）`
                : codexRunning ? `排队修复所选 (${selected.size})` : `修复所选 (${selected.size})`}
            </button>
          </div>
          <div className="hint">
            {scannedAt ? `上次扫描 ${scannedAt} · ` : ""}共 {tasks.length} 个任务存在问题
          </div>
          {groups.map((g) => (
            <div key={g.project}>
              <div className="repair-group">
                {g.project}
                <span className="repair-group-count">
                  {g.rows.filter((r) => selectableIds.has(r.threadId)).length} 个可修复
                </span>
              </div>
              {g.rows.map((t) => {
                const conflict = t.providerMismatch != null;
                const migratable = canMigrateTask(t, defaultProvider);
                const diagnosticOnly = conflict && !migratable && !hasIndependentRepair(t);
                const queued = !diagnosticOnly && queuedIds.has(t.threadId);
                return (
                  <div className="repair-file" key={t.threadId}>
                    <div className="repair-row">
                      <span className="repair-check">
                        {!queued && (
                          <input
                            type="checkbox"
                            aria-label={t.title ?? shortThreadId(t.threadId)}
                            checked={selected.has(t.threadId)}
                            disabled={busy || !selectableIds.has(t.threadId)}
                            onChange={() => onToggle(t.threadId)}
                          />
                        )}
                      </span>
                      <div className="grow">
                        <div className="repair-task-name">{t.title ?? shortThreadId(t.threadId)}</div>
                        <div className="repair-chips">
                          {t.archived && (
                            <span className="chip">
                              <span className="chip-dot" />
                              已归档（只读）
                            </span>
                          )}
                          {conflict && (
                            <span className="chip provider-conflict">
                              <span className="chip-dot bad" />
                              供应商冲突：{t.providerMismatch || "未知"} → {defaultProvider || "未知"}
                            </span>
                          )}
                          {t.modelMismatch != null && (
                            <span className="chip">
                              <span className="chip-dot model" />
                              模型不匹配
                            </span>
                          )}
                          {t.staleRoots.length > 0 && (
                            <span className="chip">
                              <span className="chip-dot cwd" />
                              目录失效
                            </span>
                          )}
                          {t.lineageBreaks.length > 0 && (
                            <span className="chip">
                              <span className="chip-dot lineage" />
                              血缘断链 ×{t.lineageBreaks.length}
                            </span>
                          )}
                          {t.oversizedImages > 0 && (
                            <span className="chip">
                              <span className="chip-dot lineage" />
                              图片瘦身 ×{t.oversizedImages}
                            </span>
                          )}
                        </div>
                        {conflict && (
                          <div className="hint">
                            {migratable
                              ? "可迁移供应商，手动提交前需确认。"
                              : "此任务的供应商冲突无法通过迁移处理。"}
                            {!migratable && !diagnosticOnly && "仅修复其他问题，模型保持不变。"}
                          </div>
                        )}
                      </div>
                      <div className="repair-status">
                        {queued && <span className="status-queue">已排队 · 退出后自动执行</span>}
                        {!queued && (
                          <span className="status-idle">
                            {t.archived ? "已归档（只读）" : migratable ? "可迁移" : diagnosticOnly ? "仅诊断" : "待修复"}
                          </span>
                        )}
                      </div>
                    </div>
                  </div>
                );
              })}
            </div>
          ))}
        </div>
      )}

      {migrationConfirmation && (
        <MigrationDialog title="确认跨供应商迁移" titleId="migration-confirm-title" onClose={onCancelMigration}>
          <p>
            所选 {migrationConfirmation.threadIds.length} 个任务将重新检查，
            其中 {migrationConfirmation.migrationIds.length} 个当前可迁移。
            符合条件的任务将迁移到 <strong>{migrationConfirmation.target}</strong>。
          </p>
          <p>迁移后下一次在 Codex 中继续对话时，任务历史会发送给 <strong>{migrationConfirmation.target}</strong>。</p>
          <p className="hint">提交后加入队列，等 Codex 完全退出才执行。迁移前会备份，执行前可在队列取消。</p>
          {!migrationConfirmEnabled && (
            <p className="msg err" role="alert">当前无法确认。请关闭弹窗并重新检查所选任务。</p>
          )}
          <div className="dialog-actions">
            <button className="primary" disabled={!migrationConfirmEnabled} onClick={onConfirmMigration}>
              确认并排队
            </button>
          </div>
        </MigrationDialog>
      )}

      {deleteTargetIds && deleteTargets.length > 0 && (
        <MigrationDialog
          title={`确认删除 ${deleteTargets.length} 个任务`}
          titleId="task-delete-confirm-title"
          onClose={() => setDeleteTargetIds(null)}
        >
          <p className="hint">将通过官方 app-server 的 thread/delete 接口删除以下任务（不直接改写 state_5.sqlite）。</p>
          <div className="tc-delete-list">
            {deleteTargets.map((t) => {
              const parentWarn = t.isParentOfOthers;
              return (
                <div className="tc-delete-item" key={t.threadId}>
                  <div>
                    <strong>{t.title ?? shortThreadId(t.threadId)}</strong>
                    <span className="hint"> · {t.project ?? "（无项目）"} · {t.shardCount} 分片 · {formatSize(t.totalBytes)}</span>
                  </div>
                  {parentWarn && (
                    <span className="chip provider-conflict">被其他任务引用</span>
                  )}
                </div>
              );
            })}
          </div>
          <label className="inline-check">
            <input
              type="checkbox"
              aria-label="删前备份分片"
              checked={backupBeforeDelete}
              onChange={(e) => setBackupBeforeDelete(e.target.checked)}
            />
            <span>删前备份分片到 deleted-backups/（逐文件校验 SHA-256，备份失败将中止删除）</span>
          </label>
          {selectedTasks.some((t) => t.isParentOfOthers) && (
            <p className="msg err">注意：所选任务中存在被其他任务引用的父分片，删除后可能影响子任务回放。</p>
          )}
          <div className="dialog-actions">
            <button onClick={() => setDeleteTargetIds(null)}>取消</button>
            <button
              className="primary danger-btn"
              disabled={actionBusy || codexRunning}
              onClick={async () => {
                const ids = [...deleteTargetIds];
                const doBak = backupBeforeDelete;
                setDeleteTargetIds(null);
                await runManageAction("delete", ids, undefined, doBak);
              }}
            >
              确认删除
            </button>
          </div>
        </MigrationDialog>
      )}

      {detailOpenId && (
        <TaskDetailDrawer
          detail={detailData}
          loading={detailLoading}
          error={detailError}
          codexRunning={codexRunning}
          actionBusy={actionBusy}
          targetOptions={targetOptions}
          onClose={() => setDetailOpenId(null)}
          onScanSingle={(tid) => {
            setDetailOpenId(null);
            setInput(tid);
            onScan(true);
          }}
          onPreviewSingle={(tid) => {
            setDetailOpenId(null);
            setInput(tid);
            onPreview();
          }}
          onMigrateSingle={(tid) => {
            setDetailOpenId(null);
            setInput(tid);
            onScan(true);
          }}
          onRename={(tid, name) => runManageAction("rename", [tid], name)}
          onArchiveToggle={(tid, archive) =>
            runManageAction(archive ? "archive" : "unarchive", [tid])
          }
          onOpenFolder={handleOpenFolder}
          onRequestDelete={(tid) => {
            setBackupBeforeDelete(false);
            setDeleteTargetIds([tid]);
          }}
        />
      )}
    </div>
  );
}
