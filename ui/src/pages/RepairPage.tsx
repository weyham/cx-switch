import { useEffect, useRef, useState, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  canMigrateTask,
  hasIndependentRepair,
  type AutoQueueState,
  type AutoRepairResult,
  type CleanupPolicy,
  type CleanupPreview,
  type CleanupResult,
  type CompatReport,
  type MigrationConfirmation,
  type MigrationPreview,
  type PreviewState,
  type RepairProgress,
  type UnifiedTask,
} from "../types";
import { shortThreadId } from "./RepairLogPage";

function formatMb(bytes: number): string {
  if (bytes <= 0) return "0 MB";
  const mb = bytes / (1024 * 1024);
  if (mb < 0.01) return "< 0.01 MB";
  return `${mb.toFixed(2)} MB`;
}

type BackupModeChoice = "keep" | "older" | "all";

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
          <div className="msg status-queue">当前供应商与目标不同。可在修复页扫描迁移资格。</div>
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

  return (
    <div className="page-body">
      <div className="page-head">
        <h2>任务修复</h2>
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
          <span>{autoQueue?.recovery_required ? "请先核对迁移记录和相邻备份，确认恢复后再继续。" : codexRunning ? "修复将进入队列，Codex 退出后自动执行" : "可以立即执行修复"}</span>
        </div>
      </div>

      <AutoRepairSection
        state={autoQueue}
        error={autoQueueError}
        result={repairResult}
        previewing={previewing}
        onCancel={onAutoCancel}
        onExecute={onAutoExecute}
        onOpenLog={onOpenLog}
      />

      <BackupCleanupCard disabled={Boolean(autoQueue?.executing)} />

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
    </div>
  );
}
