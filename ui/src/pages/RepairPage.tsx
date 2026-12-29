import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import ChangeProviderModal from "../components/ChangeProviderModal";
import CwdRepairDialog from "../components/CwdRepairDialog";
import ImageSlimSelectionDialog from "../components/ImageSlimSelectionDialog";
import ProjectGroup, { UNASSIGNED_PROJECT } from "../components/ProjectGroups";
import SubagentValidationDialog from "../components/SubagentValidationDialog";
import { groupByProject, timestampToMs } from "../projectGrouping";
import TaskDetailDrawer from "../components/TaskDetailDrawer";
import {
  selectableTaskIds,
  canApproveValidationReport,
  type AutoQueueItem,
  type AutoQueueState,
  type BatchItemOutcome,
  type CleanupPolicy,
  type CleanupPreview,
  type CleanupResult,
  type CompatReport,
  type MigrationPreview,
  type PreviewState,
  type ProviderChangeReport,
  type SubagentValidationReport,
  type RegisteredProvider,
  type RepairProgress,
  type TaskDetail,
  type TaskSummary,
  type UnifiedTask,
} from "../types";
import { shortThreadId } from "./RepairLogPage";
import { taskSeverity } from "../repairSeverity";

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

type BackupModeChoice = "keep" | "older" | "all";
type TaskViewTab = "active" | "archived" | "all";
type TaskStatusFilter = "all" | "healthy" | "needs_repair" | "complex" | "has_images" | "cwd_missing";

interface UnifiedListRow {
  threadId: string;
  title: string | null;
  project: string | null;
  modelProvider: string | null;
  model: string | null;
  projectSource: import("../types").ProjectSource | null;
  parentThreadId: string | null;
  cwdExists: boolean | null;
  shardFormat: string | null;
  totalBytes: number | null;
  updatedAt: number | null;
  archived: boolean;
  hasComplexCheckpoint: boolean;
  isParentOfOthers: boolean;
  providerMismatch: string | null;
  providerIssueKind: "missing" | "unavailable" | null;
  modelMismatch: string | null;
  staleRootsCount: number;
  lineageBreaksCount: number;
  oversizedImages: number;
  fromInventory: boolean;
  diag: UnifiedTask | null;
  inv: TaskSummary | null;
}

/// 仅统计真正的待修复项（提供商差异交由更改提供商处理，超大历史图片瘦身作为独立专项优化）。
function rowHasIssue(r: UnifiedListRow): boolean {
  return (
    (r.providerMismatch == null && r.modelMismatch != null) ||
    r.staleRootsCount > 0 ||
    r.lineageBreaksCount > 0
  );
}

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
        仅管理 Codex Switch 生成的迁移、图片瘦身、血缘回填、全局状态、投影与任务删前备份（不触碰 config.toml 备份或外部插件目录）。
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
  previewing,
  onCancel,
  onExecute,
  onOpenLog,
}: {
  state: AutoQueueState | null;
  error: string | null;
  previewing: boolean;
  onCancel: (threadId: string) => void;
  onExecute: () => void;
  onOpenLog: () => void;
}) {
  const queue = state?.queue ?? null;
  const pending = queue?.items.filter((i) => i.status === "pending") ?? [];
  const pendingMigrations = pending.filter((item) => item.migrationFrom).length;
  const executablePending = pending.filter((item) => !item.requiresValidation);
  const validationPending = pending.length - executablePending.length;
  const codexRunning = state?.codex_running ?? false;
  const executing = state?.executing ?? false;
  const [expandedOverride, setExpandedOverride] = useState<boolean | null>(null);
  const expanded = expandedOverride ?? pending.length <= 5;
  const setExpanded = (v: boolean) => setExpandedOverride(v);
  const [approvingId, setApprovingId] = useState<string | null>(null);
  const [approveError, setApproveError] = useState<string | null>(null);
  const [validationReports, setValidationReports] = useState<Record<string, SubagentValidationReport>>({});
  const [validationItemId, setValidationItemId] = useState<string | null>(null);

  const targetOf = (item: AutoQueueItem) => ({
    threadId: item.threadId,
    targetProvider: item.targetProvider ?? queue?.targetProvider ?? null,
    targetModel: item.targetModel ?? queue?.targetModel ?? null,
  });

  const approveValidatedItem = async (item: AutoQueueItem) => {
    if (approvingId) return;
    if (!canApproveValidationReport(targetOf(item), validationReports[item.threadId])) return;
    setApprovingId(item.threadId);
    setApproveError(null);
    try {
      await invoke<{ approved: number }>("approve_subagent_migration", { threadIds: [item.threadId] });
    } catch (e) {
      setApproveError(`副本验收放行失败：${e}`);
    } finally {
      setApprovingId(null);
    }
  };
  const activeValidationItem = validationItemId
    ? (pending.find((item) => item.threadId === validationItemId) ?? null)
    : null;

  return (
    <div className="card">
      <div className="card-title repair-queue-title">
        队列与迁移
        <button className="link-btn" onClick={onOpenLog}>
          查看修复记录 →
        </button>
      </div>
      <p className="hint">
        切换模型或提供商时不再自动扫描或入队。请在下方任务列表中运行「深度诊断」并勾选入队；
        排队任务会在 Codex 完全退出后执行，执行前可取消。
        {queue?.targetModel ? ` 当前目标模型：${queue.targetModel}` : ""}
      </p>
      {pending.length > 0 && (
        <div className="repair-result">
          <div className="repair-file">
            <div className="repair-file-path">
              待执行 {pending.length} 个任务
              {pendingMigrations > 0 && ` · 含 ${pendingMigrations} 个提供商迁移`}
            </div>
            <div className="repair-file-meta">
              Codex 完全退出后执行
              <button className="link-btn" onClick={() => setExpanded(!expanded)}>
                {expanded ? "收起" : "展开详情"}
              </button>
            </div>
          </div>
          {pendingMigrations > 0 && (
            <p className="hint">迁移前会备份。迁移后继续对话时，任务历史会发送给 {queue?.targetProvider || "目标提供商"}。</p>
          )}
          {expanded &&
            pending.map((item) => {
              const target = targetOf(item);
              const itemReport = validationReports[item.threadId];
              const canApprove = canApproveValidationReport(target, itemReport);
              return (
              <div className="repair-file" key={item.threadId}>
                <div className="repair-file-path">
                  {item.project ? `${item.project} › ` : ""}
                  {item.title ?? shortThreadId(item.threadId)}
                </div>
                <div className="repair-file-meta">
                  <span className="pill queue-provider-pill">
                    {item.migrationFrom || target.targetProvider || "未记录"}
                  </span>{" "}
                  {item.targetCwd && item.kinds?.cwd
                    ? `修复工作目录：${item.targetCwd}`
                    : item.migrationFrom
                    ? `更改提供商：${item.migrationFrom} → ${target.targetProvider || "目标提供商"}`
                    : item.targetProvider && item.targetModel && item.kinds?.model
                      ? `更改模型：${item.targetProvider} / ${item.targetModel}`
                      : item.kinds?.images && !item.kinds?.model && !item.kinds?.roots && !item.kinds?.lineage
                        ? "图片瘦身"
                        : "待执行"}
                  {item.requiresValidation && <span className="status-queue">待副本验收</span>}
                  {item.requiresValidation && (
                    <button
                      type="button"
                      className="link-btn"
                      aria-label={itemReport
                        ? `查看验收报告 ${item.threadId}`
                        : `副本验收 ${item.threadId}`}
                      disabled={executing}
                      onClick={() => setValidationItemId(item.threadId)}
                    >
                      {itemReport ? "查看验收报告" : "副本验收"}
                    </button>
                  )}
                  {item.requiresValidation && (
                    <button
                      type="button"
                      className="link-btn"
                      disabled={executing || approvingId !== null || !canApprove}
                      title={canApprove
                        ? "确认副本验收报告通过且原任务未变化，允许该单项执行"
                        : "请先完成副本验收并查看通过报告"}
                      onClick={() => void approveValidatedItem(item)}
                    >
                      {approvingId === item.threadId
                        ? "放行中…"
                        : canApprove ? "确认验收结果并允许执行" : "允许执行"}
                    </button>
                  )}
                  <button className="link-btn" disabled={executing} onClick={() => onCancel(item.threadId)}>
                    取消
                  </button>
                </div>
              </div>
              );
            })}
        </div>
      )}
      {pending.length === 0 && <p className="hint">当前没有排队任务。</p>}
      {validationPending > 0 && (
        <p className="hint">子代理入队时的风险勾选不等于副本验收；请先在隔离副本验证续跑通过，再逐项点击放行。放行仅解除阻塞；multi-agent v2 子代理受 app-server 直发输入限制，最终以「修复记录」中的实际执行结果为准。</p>
      )}
      {approveError && <div className="msg err" role="alert">{approveError}</div>}
      {error && <div className="msg err">{error}</div>}
      {activeValidationItem && (
        <SubagentValidationDialog
          threadId={activeValidationItem.threadId}
          title={activeValidationItem.title}
          targetProvider={targetOf(activeValidationItem).targetProvider ?? ""}
          targetModel={targetOf(activeValidationItem).targetModel ?? ""}
          initialReport={validationReports[activeValidationItem.threadId] ?? null}
          onReport={(report) => {
            const id = activeValidationItem.threadId;
            setValidationReports((prev) => {
              const next = { ...prev };
              if (report) next[id] = report;
              else delete next[id];
              return next;
            });
          }}
          onClose={() => setValidationItemId(null)}
        />
      )}
      {pending.length > 0 && (
        <div className="repair-row">
          {validationPending > 0 && <span className="hint">另有 {validationPending} 个子代理任务待副本验收，暂不会执行</span>}
          <button
            className="primary"
            disabled={codexRunning || executing || previewing || state?.recovery_required || executablePending.length === 0}
            onClick={onExecute}
          >
            {executing ? "执行中…" : pendingMigrations > 0
              ? `执行队列 (${executablePending.length})`
              : `立即修复 (${executablePending.length})`}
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
          <dt>提供商</dt>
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
          <div className="msg status-queue">当前提供商与目标不同。可在任务列表中查看迁移资格。</div>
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
              <p className="hint">加密推理需复核目标提供商能否读取。</p>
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
  selectableIds,
  busy,
  error,
  scannedAt,
  defaultModel,
  onScan,
  onRepairSelected,
  onRefreshQueue,
  repairUnavailable,
  scanning,
  repairProgress,
  compatReport,
  compatBusy,
  compatCopied,
  onRunCompatCheck,
  onCopyCompatSummary,
  batchRefreshSeq = 0,
  panelHiddenSeq = 0,
  lastBatchThreadIds,
  onProviderChangeReport,
}: {
  autoQueue: AutoQueueState | null;
  autoQueueError: string | null;
  onAutoCancel: (threadId: string) => void;
  onAutoExecute: () => void;
  onOpenLog: () => void;
  input: string;
  setInput: (v: string) => void;
  preview: PreviewState;
  onPreview: (targetInput?: string) => void | Promise<void>;
  onClosePreview: () => void;
  tasks: UnifiedTask[] | null;
  selectableIds: ReadonlySet<string>;
  busy: boolean;
  error: string | null;
  scannedAt: string | null;
  defaultModel: string | null;
  onScan: (single: boolean, includeArchived?: boolean, targetInput?: string) => Promise<UnifiedTask[] | null>;
  onRepairSelected: (threadIds: string[]) => Promise<boolean>;
  onRefreshQueue?: () => void;
  repairUnavailable: boolean;
  scanning: boolean;
  repairProgress: RepairProgress | null;
  compatReport: CompatReport | null;
  compatBusy: boolean;
  compatCopied: boolean;
  onRunCompatCheck: () => void;
  onCopyCompatSummary: () => void;
  batchRefreshSeq?: number;
  panelHiddenSeq?: number;
  lastBatchThreadIds?: string[];
  onProviderChangeReport?: (report: ProviderChangeReport) => void;
}) {
  const codexRunning = autoQueue?.codex_running ?? false;
  const queueItems = autoQueue?.queue?.items ?? [];
  const queuedIds = new Set(queueItems.filter((i) => i.status === "pending").map((i) => i.threadId));
  const pendingCount = queuedIds.size;

  // ---------- 统一任务中心状态 ----------
  const [viewTab, setViewTab] = useState<TaskViewTab>("active");
  const [showGuardian, setShowGuardian] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [providerFilter, setProviderFilter] = useState("all");
  const [statusFilter, setStatusFilter] = useState<TaskStatusFilter>("all");
  const [inventory, setInventory] = useState<TaskSummary[] | null>(null);
  const [invLoading, setInvLoading] = useState(false);
  const [invError, setInvError] = useState<string | null>(null);
  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const [collapsedGroups, setCollapsedGroups] = useState<Record<string, boolean>>({});
  const [registeredProviders, setRegisteredProviders] = useState<RegisteredProvider[]>([]);
  const [defaultProvider, setDefaultProvider] = useState<string>("openai");
  const [changeProviderIds, setChangeProviderIds] = useState<string[] | null>(null);
  const [actionBusy, setActionBusy] = useState(false);
  const [batchMessage, setBatchMessage] = useState<{ kind: "ok" | "err"; text: string } | null>(null);
  const [deleteTargetIds, setDeleteTargetIds] = useState<string[] | null>(null);
  const [cwdRepairIds, setCwdRepairIds] = useState<string[] | null>(null);
  const [imagePreviewId, setImagePreviewId] = useState<string | null>(null);
  const [backupBeforeDelete, setBackupBeforeDelete] = useState(false);
  const [showQueuePanel, setShowQueuePanel] = useState(true);
  const [showBackupPanel, setShowBackupPanel] = useState(false);
  const selectAllRef = useRef<HTMLInputElement>(null);
  const prevExecutingRef = useRef(false);
  const lastRefreshSeqRef = useRef(0);
  const lastHiddenSeqRef = useRef(0);
  const detailSeqRef = useRef(0);

  // ---------- 任务详情抽屉 ----------
  const [detailOpenId, setDetailOpenId] = useState<string | null>(null);
  const [detailData, setDetailData] = useState<TaskDetail | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);

  const loadInventory = useCallback(async () => {
    setInvLoading(true);
    setInvError(null);
    try {
      const res = await invoke<{
        tasks: TaskSummary[];
        codex_running: boolean;
        default_provider?: string;
        default_model?: string | null;
        registered_providers?: RegisteredProvider[];
      }>("list_codex_tasks", {
        filter: {
          includeArchived: viewTab !== "active",
          includeGuardianReview: showGuardian,
        },
      });
      setInventory(res.tasks ?? []);
      if (res.default_provider) setDefaultProvider(res.default_provider);
      if (Array.isArray(res.registered_providers)) {
        setRegisteredProviders(res.registered_providers);
      }
    } catch (e) {
      setInvError(`${e}`);
    } finally {
      setInvLoading(false);
    }
  }, [viewTab, showGuardian]);

  useEffect(() => {
    void loadInventory();
  }, [loadInventory]);

  const handleScan = useCallback(
    async (single: boolean, targetInput?: string) => {
      const explicitTarget = (targetInput ?? input).trim();
      if (single && !explicitTarget) {
        setBatchMessage({ kind: "err", text: "请先输入任务 ID 或深链，再进行单任务诊断" });
        return;
      }
      const scanned = await onScan(single, viewTab !== "active", single ? explicitTarget : undefined);
      if (scanned) {
        setSelectedIds([...selectableTaskIds(scanned, autoQueue)]);
      }
    },
    [onScan, viewTab, autoQueue, input],
  );

  const closeDetail = useCallback(() => {
    detailSeqRef.current += 1;
    setDetailOpenId(null);
    setDetailData(null);
    setDetailError(null);
    setDetailLoading(false);
  }, []);

  const openDetail = useCallback(async (threadId: string) => {
    const seq = ++detailSeqRef.current;
    setDetailOpenId(threadId);
    setDetailLoading(true);
    setDetailError(null);
    setDetailData(null);
    try {
      const detail = await invoke<TaskDetail>("get_codex_task_detail", { threadId });
      if (seq !== detailSeqRef.current) return;
      setDetailData(detail);
    } catch (e) {
      if (seq !== detailSeqRef.current) return;
      setDetailError(`${e}`);
    } finally {
      if (seq === detailSeqRef.current) setDetailLoading(false);
    }
  }, []);

  useEffect(() => {
    const isExecuting = Boolean(autoQueue?.executing);
    const finishedByEvent = batchRefreshSeq > lastRefreshSeqRef.current;
    const finishedByFlag = prevExecutingRef.current && !isExecuting;
    prevExecutingRef.current = isExecuting;
    if (finishedByEvent || finishedByFlag) {
      lastRefreshSeqRef.current = batchRefreshSeq;
      if (lastBatchThreadIds && lastBatchThreadIds.length > 0) {
        setSelectedIds((prev) => prev.filter((id) => !lastBatchThreadIds.includes(id)));
      }
      void loadInventory();
      if (
        detailOpenId &&
        (!lastBatchThreadIds ||
          lastBatchThreadIds.length === 0 ||
          lastBatchThreadIds.includes(detailOpenId))
      ) {
        void openDetail(detailOpenId);
      }
    }
  }, [autoQueue?.executing, batchRefreshSeq, detailOpenId, lastBatchThreadIds, loadInventory, openDetail]);

  useEffect(() => {
    if (panelHiddenSeq > lastHiddenSeqRef.current) {
      lastHiddenSeqRef.current = panelHiddenSeq;
      closeDetail();
      setChangeProviderIds(null);
      setDeleteTargetIds(null);
      setImagePreviewId(null);
      setCwdRepairIds(null);
      setBatchMessage(null);
      setSelectedIds([]);
    }
  }, [panelHiddenSeq, closeDetail]);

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
        setSelectedIds((ids) => ids.filter((id) => !threadIds.includes(id)));
        if (detailOpenId && threadIds.includes(detailOpenId)) {
          closeDetail();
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
          status: statusFilter === "all" ? null : statusFilter,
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

  // ---------- 合并盘点清单与深度诊断结果（单一事实源列表） ----------
  const diagMap = new Map<string, UnifiedTask>();
  for (const d of tasks ?? []) {
    diagMap.set(d.threadId, d);
  }
  const mergedRows: UnifiedListRow[] = [];
  const seenIds = new Set<string>();
  for (const inv of inventory ?? []) {
    const diag = diagMap.get(inv.threadId) ?? null;
    seenIds.add(inv.threadId);
    mergedRows.push({
      threadId: inv.threadId,
      title: inv.title ?? diag?.title ?? null,
      project: inv.project ?? diag?.project ?? null,
      modelProvider: inv.modelProvider,
      model: inv.model,
      projectSource: inv.projectSource ?? diag?.projectSource ?? null,
      parentThreadId: inv.parentThreadId ?? diag?.parentThreadId ?? null,
      cwdExists: inv.cwdExists ?? diag?.cwdExists ?? null,
      shardFormat: inv.shardFormat,
      totalBytes: inv.totalBytes,
      updatedAt: inv.updatedAt,
      archived: inv.archived || diag?.archived === true,
      hasComplexCheckpoint: inv.hasComplexCheckpoint,
      isParentOfOthers: inv.isParentOfOthers,
      providerMismatch: diag?.providerMismatch ?? inv.providerMismatch,
      providerIssueKind: diag?.providerIssueKind ?? inv.providerIssueKind ?? null,
      modelMismatch: diag?.modelMismatch ?? inv.modelMismatch,
      staleRootsCount: diag ? diag.staleRoots.length : inv.staleRootsCount,
      lineageBreaksCount: diag ? diag.lineageBreaks.length : inv.lineageBreaksCount,
      oversizedImages: diag ? diag.oversizedImages : inv.oversizedImages,
      fromInventory: true,
      diag,
      inv,
    });
  }
  // 深度诊断结果中若有未出现在盘点列表里的项，直接并入同一列表（绝不渲染第二张冗余表）
  for (const diag of tasks ?? []) {
    if (seenIds.has(diag.threadId)) continue;
    mergedRows.push({
      threadId: diag.threadId,
      title: diag.title ?? null,
      project: diag.project ?? null,
      modelProvider: null,
      model: null,
      projectSource: diag.projectSource ?? null,
      parentThreadId: diag.parentThreadId ?? null,
      cwdExists: diag.cwdExists ?? null,
      shardFormat: null,
      totalBytes: null,
      updatedAt: null,
      archived: diag.archived === true,
      hasComplexCheckpoint: false,
      isParentOfOthers: false,
      providerMismatch: diag.providerMismatch ?? null,
      providerIssueKind: diag.providerIssueKind ?? null,
      modelMismatch: diag.modelMismatch ?? null,
      staleRootsCount: diag.staleRoots.length,
      lineageBreaksCount: diag.lineageBreaks.length,
      oversizedImages: diag.oversizedImages,
      fromInventory: false,
      diag,
      inv: null,
    });
  }

  const providerSet = new Set<string>();
  for (const r of mergedRows) {
    if (r.modelProvider) providerSet.add(r.modelProvider);
    if (r.providerMismatch) providerSet.add(r.providerMismatch);
  }
  const providers = [...providerSet].sort();

  const filteredRows = mergedRows.filter((r) => {
    if (viewTab === "active" && r.archived) return false;
    if (viewTab === "archived" && !r.archived) return false;
    if (providerFilter !== "all" && r.modelProvider !== providerFilter && r.providerMismatch !== providerFilter) {
      return false;
    }
    if (statusFilter === "healthy" && (rowHasIssue(r) || r.hasComplexCheckpoint)) return false;
    if (statusFilter === "needs_repair" && !rowHasIssue(r)) return false;
    if (statusFilter === "complex" && !r.hasComplexCheckpoint) return false;
    if (statusFilter === "has_images" && r.oversizedImages === 0) return false;
    if (statusFilter === "cwd_missing" && r.cwdExists !== false) return false;
    const q = searchQuery.trim().toLowerCase();
    if (q) {
      const hay = [r.threadId, r.title, r.project, r.inv?.cwd, r.model, r.modelProvider]
        .filter(Boolean)
        .join(" ")
        .toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });

  const groups = groupByProject(
    filteredRows,
    (r) => r.project,
    (r) => timestampToMs(r.updatedAt),
  ).map((bucket) => ({ project: bucket.name, rows: bucket.rows }));

  const visibleCheckableIds = filteredRows
    .filter((r) => r.fromInventory || (!queuedIds.has(r.threadId) && selectableIds.has(r.threadId)))
    .map((r) => r.threadId);
  const visibleCheckableIdSet = new Set(visibleCheckableIds);
  const visibleCheckableKey = visibleCheckableIds.join("\n");
  const effectiveSelectedSet = new Set(selectedIds.filter((id) => visibleCheckableIdSet.has(id)));

  useEffect(() => {
    setSelectedIds((prev) => {
      const next = prev.filter((id) => visibleCheckableIdSet.has(id));
      return next.length === prev.length ? prev : next;
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [visibleCheckableKey]);

  const isRowChecked = (r: UnifiedListRow) => effectiveSelectedSet.has(r.threadId);

  const toggleRow = (r: UnifiedListRow) => {
    if (!visibleCheckableIdSet.has(r.threadId)) return;
    setSelectedIds((prev) => {
      const scoped = prev.filter((id) => visibleCheckableIdSet.has(id));
      return scoped.includes(r.threadId)
        ? scoped.filter((x) => x !== r.threadId)
        : [...scoped, r.threadId];
    });
  };

  const toggleGroup = (rows: UnifiedListRow[]) => {
    const checkableInGroup = rows
      .filter((r) => visibleCheckableIdSet.has(r.threadId))
      .map((r) => r.threadId);
    if (checkableInGroup.length === 0) return;
    const allCheckedInGroup = checkableInGroup.every((id) => effectiveSelectedSet.has(id));
    setSelectedIds((prev) => {
      const scoped = prev.filter((id) => visibleCheckableIdSet.has(id));
      return allCheckedInGroup
        ? scoped.filter((id) => !checkableInGroup.includes(id))
        : [...new Set([...scoped, ...checkableInGroup])];
    });
  };

  const visibleRepairableIds = filteredRows
    .filter((r) => !queuedIds.has(r.threadId) && selectableIds.has(r.threadId))
    .map((r) => r.threadId);
  const visibleSelectedRepairIds = visibleRepairableIds.filter((id) => effectiveSelectedSet.has(id));
  const manageSelectedIds = filteredRows
    .filter((r) => r.fromInventory && effectiveSelectedSet.has(r.threadId))
    .map((r) => r.threadId);
  const changeProviderSelectedIds = manageSelectedIds.filter((id) => !queuedIds.has(id));
  const isCwdRepairableRow = (row: UnifiedListRow) =>
    row.fromInventory && !row.archived && row.cwdExists === false && row.inv?.source !== "guardian_review";
  const cwdRepairSelectedIds = manageSelectedIds.filter((id) => {
    if (queuedIds.has(id)) return false;
    const row = filteredRows.find((r) => r.threadId === id);
    return row ? isCwdRepairableRow(row) : false;
  });
  const cwdRepairEligible =
    cwdRepairSelectedIds.length > 0 && cwdRepairSelectedIds.length === manageSelectedIds.length;
  const imagePreviewTask = imagePreviewId
    ? ((inventory ?? []).find((t) => t.threadId === imagePreviewId) ?? null)
    : null;
  const imageSlimSelectedIds = filteredRows
    .filter(
      (r) =>
        !r.archived &&
        !queuedIds.has(r.threadId) &&
        r.oversizedImages > 0 &&
        effectiveSelectedSet.has(r.threadId),
    )
    .map((r) => r.threadId);
  const anyCheckedCount = visibleCheckableIds.filter((id) => effectiveSelectedSet.has(id)).length;
  const selectedQueuedCount = visibleCheckableIds.filter(
    (id) => effectiveSelectedSet.has(id) && queuedIds.has(id),
  ).length;
  const visibleSelectableCount = visibleRepairableIds.length;
  const visibleSelectedRepairCount = visibleSelectedRepairIds.length;
  const isAllVisuallyChecked =
    visibleCheckableIds.length > 0 && anyCheckedCount === visibleCheckableIds.length;
  const isIndeterminate = anyCheckedCount > 0 && anyCheckedCount < visibleCheckableIds.length;

  useEffect(() => {
    if (selectAllRef.current) {
      selectAllRef.current.indeterminate = isIndeterminate;
    }
  }, [isIndeterminate]);

  const deleteTargets = (inventory ?? []).filter((t) => deleteTargetIds?.includes(t.threadId));
  const deleteQueuedCount = deleteTargets.filter((t) => queuedIds.has(t.threadId)).length;
  const cwdRepairTargets = (inventory ?? []).filter(
    (t) => cwdRepairIds?.includes(t.threadId) && t.cwdExists === false && !t.archived && t.source !== "guardian_review",
  );
  const changeProviderTargets = (inventory ?? []).filter((t) => changeProviderIds?.includes(t.threadId));
  const previewing = preview === "loading";
  const codexDisabledTitle = codexRunning ? "Codex 运行中，请先完全退出 Codex" : undefined;
  const archiveMode = viewTab === "archived" ? "unarchive" : "archive";
  const archiveLabel = archiveMode === "unarchive" ? "取消归档" : "归档";
  const repairDisabledTitle =
    visibleSelectableCount === 0
      ? "请先运行深度诊断并勾选可修复项"
      : visibleSelectedRepairCount === 0
        ? "请先勾选可修复任务"
        : undefined;
  const mgmtDisabledTitle = codexDisabledTitle ?? (manageSelectedIds.length === 0 ? "请先勾选任务" : undefined);
  const detailForDrawer =
    detailData && detailOpenId && detailData.summary.threadId === detailOpenId ? detailData : null;
  const canActOnDetail = (tid: string) =>
    Boolean(detailOpenId && detailForDrawer && tid === detailOpenId);

  return (
    <div className="page-body tc-page">
      <div className="page-head">
        <div>
          <h2>任务中心</h2>
          <p className="page-subtitle">统一只读盘点本地任务，合并深度诊断、队列修复迁移与官方 app-server 管理</p>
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
            <div className="modal-title">正在深度诊断任务…</div>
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
          previewing={previewing}
          onCancel={onAutoCancel}
          onExecute={onAutoExecute}
          onOpenLog={onOpenLog}
        />
      )}

      {showBackupPanel && <BackupCleanupCard disabled={Boolean(autoQueue?.executing)} />}

      {/* ---------- 唯一统一的任务中心列表（盘点 + 深度诊断 + 批量修复/迁移/管理） ---------- */}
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
          <label
            className="inline-check compact-toggle tc-guardian-toggle"
            title="显示 Codex 后台自动安全审查子线程（guardian_review），默认隐藏，非普通对话"
          >
            <input
              type="checkbox"
              aria-label="显示自动审查"
              checked={showGuardian}
              onChange={(e) => setShowGuardian(e.target.checked)}
            />
            <span>显示自动审查</span>
            <span className="tc-help-icon" aria-hidden="true">ⓘ</span>
          </label>
          <div className="tc-toolbar-right">
            <button disabled={invLoading} onClick={() => void loadInventory()}>
              {invLoading ? "读取中…" : "刷新列表"}
            </button>
            <button
              className="primary"
              disabled={busy || previewing}
              onClick={() => void handleScan(false)}
            >
              {busy ? "诊断中…" : "深度诊断"}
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
            aria-label="提供商筛选"
            value={providerFilter}
            onChange={(e) => setProviderFilter(e.target.value)}
          >
            <option value="all">全部提供商</option>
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
            <option value="needs_repair">有待修复项</option>
            <option value="has_images">可瘦身图片</option>
            <option value="complex">复杂检查点</option>
            <option value="cwd_missing">工作目录失效</option>
          </select>
        </div>

        <div className="tc-deeplink-row">
          <input
            className="grow"
            value={input}
            placeholder="单任务定位：粘贴 codex://threads/… 或任务 ID"
            onChange={(e) => setInput(e.target.value)}
          />
          <button
            className="secondary-subtle"
            disabled={busy || previewing || !input.trim()}
            onClick={() => void openDetail(input.trim())}
          >
            定位详情
          </button>
          <button
            className="secondary-subtle"
            disabled={busy || previewing || autoQueue?.executing || !!repairProgress || !input.trim()}
            onClick={() => void onPreview(input.trim())}
            aria-haspopup="dialog"
          >
            {previewing ? "预检中…" : "迁移预检"}
          </button>
        </div>

        {(tasks !== null || scannedAt) && (
          <div className="hint">
            {scannedAt ? `上次深度诊断 ${scannedAt} · ` : ""}
            当前筛选：独立可修复 {visibleRepairableIds.length} 项 · 需更改提供商{" "}
            {filteredRows.filter((r) => r.providerMismatch != null && !r.archived).length} 项
            {defaultModel ? ` · 默认目标模型 ${defaultModel}` : ""}
          </div>
        )}

        {filteredRows.length > 0 && (
          <div className={`tc-batch-bar ${anyCheckedCount > 0 ? "has-selection" : ""}`}>
            <label className="tc-select-all">
              <span className="tc-check-slot">
                <input
                  ref={selectAllRef}
                  type="checkbox"
                  aria-label="全选"
                  checked={isAllVisuallyChecked}
                  disabled={busy || visibleCheckableIds.length === 0}
                  onChange={() => setSelectedIds(isAllVisuallyChecked ? [] : visibleCheckableIds)}
                />
              </span>
              <span className="tc-select-summary">
                {anyCheckedCount > 0
                  ? `已选 ${anyCheckedCount} / ${visibleCheckableIds.length}`
                  : `全选 (${visibleCheckableIds.length})`}
                {selectedQueuedCount > 0 ? ` · 其中排队 ${selectedQueuedCount}` : ""}
                {visibleSelectableCount > 0 ? ` · 可独立修复 ${visibleSelectableCount}` : ""}
              </span>
            </label>
            <div className="tc-batch-actions">
              <button
                disabled={actionBusy || changeProviderSelectedIds.length === 0}
                title={
                  changeProviderSelectedIds.length > 0
                    ? "将所选非排队任务切换至 Codex 已登记的提供商"
                    : manageSelectedIds.length > 0
                      ? "排队中的任务不可重复更改提供商，请先从队列取消"
                      : "请先勾选任务"
                }
                onClick={() => {
                  if (changeProviderSelectedIds.length === 0) return;
                  setChangeProviderIds(changeProviderSelectedIds);
                }}
              >
                更改提供商 ({changeProviderSelectedIds.length})
              </button>
              <button
                className={visibleSelectedRepairCount > 0 ? "primary" : "secondary-subtle"}
                disabled={repairUnavailable || visibleSelectedRepairCount === 0}
                title={repairDisabledTitle}
                onClick={async () => {
                  const ids = [...visibleSelectedRepairIds];
                  const ok = await onRepairSelected(ids);
                  if (ok) {
                    setSelectedIds((prev) => prev.filter((id) => !ids.includes(id)));
                  }
                }}
              >
                {codexRunning
                  ? `排队修复所选 (${visibleSelectedRepairCount})`
                  : `修复所选 (${visibleSelectedRepairCount})`}
              </button>
              <button
                disabled={imageSlimSelectedIds.length !== 1 || manageSelectedIds.length !== 1}
                title={
                  imageSlimSelectedIds.length === 1 && manageSelectedIds.length === 1
                    ? "预览并逐张选择要瘦身的图片（仅入队不立即执行）"
                    : "图片瘦身需逐任务预览，请每次只选择 1 个任务"
                }
                aria-haspopup="dialog"
                onClick={() => {
                  if (imageSlimSelectedIds.length !== 1 || manageSelectedIds.length !== 1) return;
                  setImagePreviewId(imageSlimSelectedIds[0]);
                }}
              >
                图片瘦身预览
              </button>
              {(statusFilter === "cwd_missing" || cwdRepairSelectedIds.length > 0) && (
                <button
                  disabled={actionBusy || !cwdRepairEligible}
                  title={cwdRepairEligible ? "仅为工作目录已失效的任务指定一个新目录" : "只能选择工作目录失效的任务，不能与普通任务混合选择"}
                  onClick={() => {
                    if (!cwdRepairEligible) return;
                    setCwdRepairIds(cwdRepairSelectedIds);
                  }}
                >
                  修复工作目录 ({cwdRepairSelectedIds.length})
                </button>
              )}
              <button
                disabled={actionBusy || codexRunning || manageSelectedIds.length === 0}
                title={mgmtDisabledTitle}
                onClick={() => void runManageAction(archiveMode, manageSelectedIds)}
              >
                {archiveLabel}
              </button>
              <button
                className="danger-outline"
                disabled={actionBusy || codexRunning || manageSelectedIds.length === 0}
                title={mgmtDisabledTitle}
                onClick={() => {
                  setBackupBeforeDelete(false);
                  setDeleteTargetIds(manageSelectedIds);
                }}
              >
                删除
              </button>
            </div>
          </div>
        )}

        {error && <div className="msg err">{error}</div>}
        {batchMessage && <div className={`msg ${batchMessage.kind}`}>{batchMessage.text}</div>}
        {invError && <div className="msg err">{invError}</div>}

        {inventory !== null && filteredRows.length === 0 ? (
          <p className="hint tc-empty">当前筛选条件下没有匹配的任务。</p>
        ) : (
          <div className="tc-groups">
            {groups.map((g) => {
              const collapsed = Boolean(collapsedGroups[g.project]);
              return (
                <ProjectGroup
                  key={g.project}
                  name={g.project}
                  rows={g.rows}
                  getRowId={(r) => r.threadId}
                  selectedIds={effectiveSelectedSet}
                  checkableIds={visibleCheckableIdSet}
                  onToggleGroup={toggleGroup}
                  collapsed={collapsed}
                  onToggleCollapsed={() => setCollapsedGroups((prev) => ({ ...prev, [g.project]: !collapsed }))}
                  issueCount={g.rows.filter(rowHasIssue).length}
                  renderRow={(r) => {
                    const queued = queuedIds.has(r.threadId);
                    const severity = taskSeverity(r);
                    const canCheck = visibleCheckableIdSet.has(r.threadId);
                    const checkboxDisabled = busy || !canCheck;
                    return (
                      <div
                        className={severity ? `tc-row tc-row-${severity}` : "tc-row"}
                        key={r.threadId}
                      >
                        <span className="tc-check-slot">
                          {(r.fromInventory || !queued) && (
                            <input
                              type="checkbox"
                              aria-label={r.title ?? shortThreadId(r.threadId)}
                              checked={isRowChecked(r)}
                              disabled={checkboxDisabled}
                              onChange={() => toggleRow(r)}
                            />
                          )}
                        </span>
                        <div
                          className="tc-row-main"
                          onClick={() => {
                            if (r.fromInventory) void openDetail(r.threadId);
                          }}
                        >
                          <div className="tc-row-title-line">
                            <span className="repair-task-name">{r.title ?? shortThreadId(r.threadId)}</span>
                            <span className="pill">{r.modelProvider || r.providerMismatch || "未记录"}</span>
                            {r.model && <code className="tc-model">{r.model}</code>}
                          </div>
                          <div className="tc-row-meta">
                            {r.shardFormat && <span>{r.shardFormat}</span>}
                            {r.totalBytes != null && <span>{formatSize(r.totalBytes)}</span>}
                            {r.updatedAt != null && <span>{formatRelativeTime(r.updatedAt)}</span>}
                            {r.archived && <span className="chip">已归档（只读）</span>}
                            {r.providerMismatch != null && (
                              <span className="chip error-chip">
                                {r.providerIssueKind === "missing" ? "提供商不存在" : "提供商失效"}
                              </span>
                            )}
                            {r.providerMismatch == null && r.modelMismatch != null && (
                              <span className="chip error-chip">模型失效</span>
                            )}
                            {r.lineageBreaksCount > 0 && (
                              <span className="chip error-chip">血缘断链 ×{r.lineageBreaksCount}</span>
                            )}
                            {r.cwdExists === false && <span className="chip error-chip">工作目录不存在</span>}
                            {r.staleRootsCount > 0 && <span className="chip warn-chip">目录失效</span>}
                            {r.oversizedImages > 0 && (
                              <span className="chip warn-chip">图片瘦身 ×{r.oversizedImages}</span>
                            )}
                            {r.hasComplexCheckpoint && <span className="chip warn-chip">复杂检查点</span>}
                            {r.isParentOfOthers && <span className="chip warn-chip">被其他任务引用</span>}
                            {r.inv?.source === "subagent" && (
                              <span className="chip warn-chip">子代理 / fork</span>
                            )}
                            {r.projectSource === "parent" && (
                              <span className="project-inheritance-pill">项目名继承自父任务</span>
                            )}
                            {queued && <span className="status-queue">已排队 · 退出后自动执行</span>}
                          </div>
                        </div>
                        <div className="tc-row-actions">
                          {r.fromInventory && (
                            <button className="usage-mini-btn" onClick={() => void openDetail(r.threadId)}>
                              详情
                            </button>
                          )}
                          <button
                            className="usage-mini-btn secondary-subtle"
                            aria-label={`诊断任务 ${r.threadId}`}
                            disabled={busy || previewing}
                            onClick={() => {
                              setInput(r.threadId);
                              void handleScan(true, r.threadId);
                            }}
                          >
                            诊断
                          </button>
                          {r.fromInventory && !r.archived && (r.oversizedImages > 0 || r.shardFormat?.endsWith(".zst")) && (
                            <button
                              className="usage-mini-btn secondary-subtle"
                              aria-label={`图片瘦身预览 ${r.threadId}`}
                              onClick={() => setImagePreviewId(r.threadId)}
                            >
                              图片瘦身
                            </button>
                          )}
                        </div>
                      </div>
                    );
                  }}
                />
              );
            })}
          </div>
        )}
      </section>

      {preview && preview !== "loading" && (
        <MigrationDialog title="迁移预检" titleId="migration-title" onClose={onClosePreview}>
          <p className="hint">仅在本地只读检查，未向提供商发送请求，也未迁移任务。</p>
          {preview === "error" ? (
            <div className="msg err" role="alert">无法完成预检。请检查任务 ID 或深链，确认本地任务可用后重试。</div>
          ) : (
            <MigrationDetails result={preview} />
          )}
        </MigrationDialog>
      )}

      {imagePreviewId && (
        <ImageSlimSelectionDialog
          threadId={imagePreviewId}
          title={imagePreviewTask?.title}
          shardFormat={imagePreviewTask?.shardFormat}
          onClose={() => setImagePreviewId(null)}
          onDone={(report) => {
            const id = imagePreviewId;
            setImagePreviewId(null);
            onProviderChangeReport?.(report);
            onRefreshQueue?.();
            setShowQueuePanel(true);
            setSelectedIds((prev) => prev.filter((item) => item !== id));
            if (report.enqueued > 0) {
              setBatchMessage({
                kind: "ok",
                text: `已加入图片瘦身队列 ${report.enqueued} 项（仅入队未执行，需 Codex 完全退出后处理，可在队列取消）。`,
              });
            }
            void loadInventory();
          }}
        />
      )}

      {deleteTargetIds && deleteTargets.length > 0 && (
        <MigrationDialog
          title={`确认删除 ${deleteTargets.length} 个任务`}
          titleId="task-delete-confirm-title"
          onClose={() => setDeleteTargetIds(null)}
        >
          <p className="hint">将通过官方 app-server 的 thread/delete 接口删除以下任务（不直接改写 state_5.sqlite）。</p>
          <div className="tc-delete-list">
            {deleteTargets.map((t) => (
              <div className="tc-delete-item" key={t.threadId}>
                <div>
                  <strong>{t.title ?? shortThreadId(t.threadId)}</strong>
                  <span className="hint"> · {t.project ?? UNASSIGNED_PROJECT} · {t.shardCount} 分片 · {formatSize(t.totalBytes)}</span>
                </div>
                {t.isParentOfOthers && (
                  <span className="chip warn-chip">被其他任务引用</span>
                )}
              </div>
            ))}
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
          {deleteQueuedCount > 0 && (
            <p className="msg status-queue" role="note">
              其中 {deleteQueuedCount} 个任务仍在队列中，删除成功后将同时取消对应队列项；删除失败或中止则保留队列项
            </p>
          )}
          {deleteTargets.some((t) => t.isParentOfOthers) && (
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

      {cwdRepairIds && cwdRepairTargets.length > 0 && (
        <CwdRepairDialog
          tasks={cwdRepairTargets}
          codexRunning={codexRunning}
          onClose={() => setCwdRepairIds(null)}
          onSuccess={(report) => {
            setCwdRepairIds(null);
            onProviderChangeReport?.(report);
            setBatchMessage({
              kind: report.enqueued > 0 ? "ok" : "err",
              text: `工作目录修复已入队：${report.enqueued} 项${report.skipped.length > 0 ? `，跳过 ${report.skipped.length} 项` : ""}`,
            });
            setShowQueuePanel(true);
            setSelectedIds((prev) => prev.filter((id) => !cwdRepairTargets.some((t) => t.threadId === id)));
            void loadInventory();
          }}
        />
      )}

      {changeProviderIds && changeProviderTargets.length > 0 && (
        <ChangeProviderModal
          tasks={changeProviderTargets}
          registeredProviders={
            registeredProviders.length > 0
              ? registeredProviders
              : [{ id: defaultProvider || "openai", name: defaultProvider || "OpenAI", isActive: true }]
          }
          defaultProvider={defaultProvider}
          codexRunning={codexRunning}
          onClose={() => setChangeProviderIds(null)}
          onSuccess={(report: ProviderChangeReport, tp: string) => {
            setChangeProviderIds(null);
            onProviderChangeReport?.(report);
            const skipNote =
              report.skipped.length > 0
                ? `（跳过 ${report.skipped.length} 项，详情见结果弹窗）`
                : "";
            setBatchMessage({
              kind: report.enqueued > 0 ? "ok" : "err",
              text: `已加入更改提供商队列（→ ${tp}）：入队 ${report.enqueued} 项${skipNote}`,
            });
            setShowQueuePanel(true);
            setSelectedIds((prev) => prev.filter((id) => !changeProviderTargets.some((t) => t.threadId === id)));
          }}
        />
      )}

      {detailOpenId && (
        <TaskDetailDrawer
          detail={detailForDrawer}
          loading={detailLoading}
          error={detailError}
          codexRunning={codexRunning}
          actionBusy={actionBusy}
          onClose={closeDetail}
          onScanSingle={(tid) => {
            if (!canActOnDetail(tid)) return;
            closeDetail();
            setInput(tid);
            void handleScan(true, tid);
          }}
          onPreviewSingle={(tid) => {
            if (!canActOnDetail(tid)) return;
            closeDetail();
            setInput(tid);
            void onPreview(tid);
          }}
          onOpenChangeProvider={(tid) => {
            if (!canActOnDetail(tid)) return;
            closeDetail();
            setChangeProviderIds([tid]);
          }}
          onRename={async (tid, name) => {
            if (!canActOnDetail(tid)) return;
            await runManageAction("rename", [tid], name);
          }}
          onArchiveToggle={async (tid, archive) => {
            if (!canActOnDetail(tid)) return;
            await runManageAction(archive ? "archive" : "unarchive", [tid]);
          }}
          onOpenFolder={async (tid) => {
            if (!canActOnDetail(tid)) return;
            await handleOpenFolder(tid);
          }}
          onRequestDelete={(tid) => {
            if (!canActOnDetail(tid)) return;
            setBackupBeforeDelete(false);
            setDeleteTargetIds([tid]);
          }}
        />
      )}
    </div>
  );
}
