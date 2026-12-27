import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import UsageDialog from "./UsageDialog";
import RepairResultModal from "./components/RepairResultModal";
import SettingsModal from "./components/SettingsModal";
import UsagePage from "./pages/UsagePage";
import RepairLogPage from "./pages/RepairLogPage";
import RepairPage from "./pages/RepairPage";
import {
  canMigrateTask,
  emptyConfig,
  selectableTaskIds,
  toConfig,
  toEntryRows,
  type AggregatedModelPreview,
  type ApiKeyStatus,
  type AppInfo,
  type AutoQueueState,
  type AutoRepairResult,
  type BatchRepairEntry,
  type BatchRepairSummary,
  type CompatReport,
  type EntryRow,
  type MigrationConfirmation,
  type MigrationPreview,
  type Page,
  type PreviewState,
  type ProviderChangeReport,
  type ProviderChangeSkip,
  type RepairProgress,
  type RepairRecord,
  type RouteBalance,
  type RuntimeInfo,
  type SettingsTab,
  type ShimConfig,
  type Status,
  type UnifiedScanReport,
  type UnifiedTask,
  type UsageDisplay,
} from "./types";
import "./App.css";

export default function App() {
  const [page, setPage] = useState<Page>("usage");
  const [settingsTab, setSettingsTab] = useState<SettingsTab | null>(null);
  const [updateBadge, setUpdateBadge] = useState<{
    version: string;
    ready: boolean;
    manualOnly: boolean;
  } | null>(null);
  const [status, setStatus] = useState<Status | null>(null);
  const [balances, setBalances] = useState<RouteBalance[]>([]);
  const [usageDisplay, setUsageDisplay] = useState<UsageDisplay>("used");
  const [appInfo, setAppInfo] = useState<AppInfo | null>(null);
  const [updateBusy, setUpdateBusy] = useState(false);
  const [updateMessage, setUpdateMessage] = useState<string | null>(null);
  const [compatReport, setCompatReport] = useState<CompatReport | null>(null);
  const [compatBusy, setCompatBusy] = useState(false);
  const [compatCopied, setCompatCopied] = useState(false);

  // 设置页状态
  const [rows, setRows] = useState<EntryRow[]>([]);
  const [usageEdit, setUsageEdit] = useState<number | null>(null);
  const [base, setBase] = useState<ShimConfig>(emptyConfig);
  const [message, setMessage] = useState<{ kind: "ok" | "err"; text: string } | null>(null);
  const [saving, setSaving] = useState(false);
  const [runtimeInfo, setRuntimeInfo] = useState<RuntimeInfo | null>(null);
  const [runtimeError, setRuntimeError] = useState<string | null>(null);
  const [keyStatuses, setKeyStatuses] = useState<Record<string, ApiKeyStatus>>({});
  const [aggregatedModels, setAggregatedModels] = useState<AggregatedModelPreview[]>([]);
  const [multiAgentNote, setMultiAgentNote] = useState("");

  // 修复页状态（统一扫描）
  const [repairInput, setRepairInput] = useState("");
  const [preview, setPreview] = useState<PreviewState>(null);
  const previewRequest = useRef<{ stale: boolean } | null>(null);
  const [migrationConfirmation, setMigrationConfirmation] = useState<MigrationConfirmation | null>(null);
  const submittingRepairs = useRef(false);
  const [unifiedTasks, setUnifiedTasks] = useState<UnifiedTask[] | null>(null);
  const [unifiedSelected, setUnifiedSelected] = useState<string[]>([]);
  const [includeArchived, setIncludeArchived] = useState(false);
  const [unifiedBusy, setUnifiedBusy] = useState(false);
  const [scanning, setScanning] = useState(false);
  const [repairProgress, setRepairProgress] = useState<RepairProgress | null>(null);
  const [repairResult, setRepairResult] = useState<AutoRepairResult | null>(null);
  const [unifiedError, setUnifiedError] = useState<string | null>(null);
  const [unifiedScannedAt, setUnifiedScannedAt] = useState<string | null>(null);
  const [autoQueue, setAutoQueue] = useState<AutoQueueState | null>(null);
  const [autoQueueError, setAutoQueueError] = useState<string | null>(null);
  const [batchSummary, setBatchSummary] = useState<BatchRepairSummary | null>(null);
  const [batchRefreshSeq, setBatchRefreshSeq] = useState(0);
  const [lastBatchThreadIds, setLastBatchThreadIds] = useState<string[]>([]);
  const pendingEnqueueSkipsRef = useRef<ProviderChangeSkip[]>([]);
  const [repairLog, setRepairLog] = useState<RepairRecord[] | null>(null);
  const [repairLogQuery, setRepairLogQuery] = useState("");
  const [defaultModel, setDefaultModel] = useState<string | null>(null);
  const [defaultProvider, setDefaultProvider] = useState<string | null>(null);

  const refreshStatus = useCallback(async () => {
    try {
      setStatus(await invoke<Status>("get_status"));
    } catch {
      /* 忽略瞬时错误 */
    }
  }, []);

  const refreshBalances = useCallback(async () => {
    try {
      const res = await invoke<{ usage_display?: UsageDisplay; routes: RouteBalance[] }>("get_balances");
      setBalances(res.routes ?? []);
      if (res.usage_display === "used" || res.usage_display === "left") {
        setUsageDisplay(res.usage_display);
      }
    } catch {
      /* 忽略瞬时错误 */
    }
  }, []);

  const changeUsageDisplay = useCallback(async (mode: UsageDisplay) => {
    setUsageDisplay(mode);
    try {
      const res = await invoke<{ usage_display: UsageDisplay }>("set_usage_display", { mode });
      if (res.usage_display === "used" || res.usage_display === "left") {
        setUsageDisplay(res.usage_display);
      }
    } catch (e) {
      setMessage({ kind: "err", text: `切换展示口径失败：${e}` });
    }
  }, []);

  const refreshEntryBalance = useCallback(async (entryKey: string) => {
    try {
      const updated = await invoke<RouteBalance>("refresh_entry_balance", { entryKey });
      setBalances((prev) => {
        const idx = prev.findIndex((b) => b.name === updated.name);
        if (idx < 0) return [...prev, updated];
        const next = prev.slice();
        next[idx] = updated;
        return next;
      });
    } catch {
      void refreshBalances();
    }
  }, [refreshBalances]);

  const refreshKeyStatuses = useCallback(async () => {
    try {
      const res = await invoke<{ statuses: Record<string, ApiKeyStatus> }>("get_entry_api_key_statuses");
      setKeyStatuses(res.statuses ?? {});
    } catch {
      /* 忽略旧版或测试 mock 缺命令 */
    }
  }, []);

  const refreshAggregated = useCallback(async () => {
    try {
      const res = await invoke<{ models: AggregatedModelPreview[]; multi_agent_note: string }>("get_aggregated_models");
      setAggregatedModels(res.models ?? []);
      setMultiAgentNote(res.multi_agent_note ?? "");
    } catch {
      /* 忽略旧版或测试 mock 缺命令 */
    }
  }, []);

  const manualRefreshBalances = async () => {
    try {
      await invoke("refresh_balances");
      setTimeout(refreshBalances, 2000);
    } catch {
      /* 忽略瞬时错误 */
    }
  };

  const refreshCompatReport = useCallback(async () => {
    try {
      setCompatReport(await invoke<CompatReport | null>("get_compat_report"));
    } catch {
      /* 忽略旧版或测试 mock 缺命令 */
    }
  }, []);

  const runCompatCheck = async () => {
    setCompatBusy(true);
    setCompatCopied(false);
    try {
      setCompatReport(await invoke<CompatReport>("run_compat_check_now"));
    } catch (e) {
      setMessage({ kind: "err", text: `兼容自检失败：${e}` });
    } finally {
      setCompatBusy(false);
    }
  };

  const copyCompatSummary = async () => {
    if (!compatReport?.redacted_summary) return;
    try {
      await navigator.clipboard.writeText(compatReport.redacted_summary);
      setCompatCopied(true);
      setTimeout(() => setCompatCopied(false), 2000);
    } catch {
      /* 忽略剪贴板不可用 */
    }
  };

  useEffect(() => {
    (async () => {
      try {
        const res = await invoke<{ config: ShimConfig; source: string }>("get_config");
        setBase(res.config);
        setRows(toEntryRows(res.config));
      } catch (e) {
        setMessage({ kind: "err", text: `读取配置失败：${e}` });
      }
      refreshStatus();
      refreshBalances();
      refreshKeyStatuses();
      refreshAggregated();
      refreshCompatReport();
      try {
        setAppInfo(await invoke<AppInfo>("get_app_info"));
      } catch (e) {
        setUpdateMessage(`读取应用信息失败：${e}`);
      }
      try {
        setRuntimeInfo(await invoke<RuntimeInfo>("get_runtime_info"));
      } catch (e) {
        setRuntimeError(`${e}`);
      }
    })();
    const timer = setInterval(refreshStatus, 5000);
    const timer2 = setInterval(refreshBalances, 30000);
    return () => {
      clearInterval(timer);
      clearInterval(timer2);
    };
  }, [refreshStatus, refreshBalances, refreshKeyStatuses, refreshAggregated]);

  const checkUpdate = async () => {
    setUpdateBusy(true);
    setUpdateMessage(null);
    try {
      const result = await invoke<AppInfo>("check_update");
      setAppInfo(result);
      setUpdateMessage(result.update_note);
    } catch (e) {
      setUpdateMessage(`检查更新失败：${e}`);
    } finally {
      setUpdateBusy(false);
    }
  };

  const openExternal = async (url: string) => {
    try {
      await invoke("open_external_url", { url });
    } catch (e) {
      setUpdateMessage(`打开链接失败：${e}`);
    }
  };

  const downloadUpdate = async () => {
    setUpdateBusy(true);
    try {
      const result = await invoke<AppInfo>("update_download");
      setAppInfo(result);
      setUpdateMessage(result.update_note);
    } catch (e) {
      setUpdateMessage(`下载更新失败：${e}`);
    } finally {
      setUpdateBusy(false);
    }
  };

  const installUpdate = async () => {
    setUpdateBusy(true);
    try {
      await invoke("update_install");
    } catch (e) {
      setUpdateMessage(`安装更新失败：${e}`);
      setUpdateBusy(false);
    }
  };

  const addr = status?.running ? status.addr : null;

  // ---------- 设置页逻辑 ----------

  const persistConfig = useCallback(
    async (nextRows: EntryRow[], nextBase: ShimConfig, okText = "已保存，代理已重启"): Promise<string | null> => {
      setSaving(true);
      setMessage(null);
      try {
        const config = toConfig(nextRows, nextBase);
        await invoke<{ path: string }>("save_config", { config });
        setBase(config);
        setRows(toEntryRows(config));
        setMessage({ kind: "ok", text: okText });
        void refreshAggregated();
        void refreshKeyStatuses();
        setTimeout(() => {
          void refreshStatus();
        }, 500);
        return null;
      } catch (e) {
        const err = `${e}`;
        setMessage({ kind: "err", text: err });
        return err;
      } finally {
        setSaving(false);
      }
    },
    [refreshAggregated, refreshKeyStatuses, refreshStatus],
  );

  // ---------- 修复页逻辑（统一扫描） ----------
  const selectableIds = selectableTaskIds(unifiedTasks ?? [], autoQueue, defaultProvider);
  const selectedIds = new Set(unifiedSelected.filter((id) => selectableIds.has(id)));
  const migrationIds = (unifiedTasks ?? [])
    .filter((task) => selectedIds.has(task.threadId) && canMigrateTask(task, defaultProvider))
    .map((task) => task.threadId);

  const changeRepairInput = useCallback((value: string) => {
    if (previewRequest.current) previewRequest.current.stale = true;
    setPreview((state) => (state === "loading" ? state : null));
    setRepairInput(value);
  }, []);

  const previewMigration = async () => {
    const input = repairInput.trim();
    if (!input || unifiedBusy || autoQueue?.executing || repairProgress || previewRequest.current) return;
    const request = { stale: false };
    previewRequest.current = request;
    setPreview("loading");
    let result: MigrationPreview | "error";
    try {
      result = await invoke<MigrationPreview>("preview_migration", { input });
    } catch {
      result = "error";
    }
    previewRequest.current = null;
    setPreview(request.stale ? null : result);
  };

  const scanUnified = async (single: boolean) => {
    setMigrationConfirmation(null);
    setUnifiedBusy(true);
    setScanning(true);
    setUnifiedError(null);
    setRepairResult(null);
    try {
      const res = await invoke<UnifiedScanReport>("scan_unified", {
        input: single ? repairInput.trim() : null,
        includeArchived,
      });
      setUnifiedTasks(res.tasks);
      setDefaultModel(res.default_model);
      setDefaultProvider(res.default_provider);
      setUnifiedScannedAt(
        new Date().toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" }),
      );
      const eligible = selectableTaskIds(res.tasks, autoQueue, res.default_provider);
      setUnifiedSelected(
        res.tasks
          .filter((task) => eligible.has(task.threadId) && !canMigrateTask(task, res.default_provider))
          .map((task) => task.threadId),
      );
    } catch (e) {
      setUnifiedError(`${e}`);
    } finally {
      setUnifiedBusy(false);
      setScanning(false);
    }
  };

  const toggleUnifiedTask = (threadId: string) => {
    if (!selectableIds.has(threadId)) return;
    setUnifiedSelected((ids) =>
      ids.includes(threadId) ? ids.filter((id) => id !== threadId) : [...ids, threadId],
    );
  };

  const toggleAllUnified = () => {
    setUnifiedSelected(selectedIds.size === selectableIds.size ? [] : [...selectableIds]);
  };

  const runAutoRepair = async () => {
    setRepairResult(null);
    setRepairResult(await invoke<AutoRepairResult>("execute_auto_repair_now"));
  };

  const repairUnavailable =
    unifiedBusy ||
    preview === "loading" ||
    Boolean(autoQueue?.executing || autoQueue?.recovery_required || repairProgress);
  const confirmedSelectionMatches =
    migrationConfirmation !== null &&
    migrationConfirmation.target === defaultProvider &&
    migrationConfirmation.threadIds.length === selectedIds.size &&
    migrationConfirmation.threadIds.every((id) => selectedIds.has(id)) &&
    migrationConfirmation.migrationIds.length === migrationIds.length &&
    migrationConfirmation.migrationIds.every((id) => migrationIds.includes(id));

  const enqueueRepairs = async (threadIds: string[], migrationTarget: string | null) => {
    if (repairUnavailable || submittingRepairs.current) return;
    submittingRepairs.current = true;
    setUnifiedBusy(true);
    setUnifiedError(null);
    setRepairResult(null);
    try {
      const { enqueued } = await invoke<{ enqueued: number }>("enqueue_unified_repairs", {
        threadIds,
        migrationTarget,
        migrationIds: migrationTarget ? migrationIds : [],
      });
      if (enqueued === 0) {
        setUnifiedError("没有任务入队，请重新扫描任务状态。");
        return;
      }
      if (enqueued < threadIds.length) {
        setUnifiedError(`已处理 ${enqueued} / ${threadIds.length} 个任务的入队请求，请重新扫描查看剩余任务。`);
      }
      if (migrationTarget === null && !autoQueue?.codex_running) {
        try {
          await runAutoRepair();
        } catch {
          /* 队列由后台 tick 接管 */
        }
      }
      setUnifiedSelected([]);
    } catch (e) {
      setUnifiedError(`${e}`);
    } finally {
      submittingRepairs.current = false;
      setUnifiedBusy(false);
      void refreshAutoQueue();
    }
  };

  const repairUnifiedSelected = () => {
    if (repairUnavailable || selectedIds.size === 0 || migrationConfirmation) return;
    const threadIds = [...selectedIds];
    if (migrationIds.length > 0) {
      if (!defaultProvider) return;
      setMigrationConfirmation({ target: defaultProvider, threadIds, migrationIds });
      return;
    }
    return enqueueRepairs(threadIds, null);
  };

  const confirmMigration = () => {
    if (!migrationConfirmation || !confirmedSelectionMatches || repairUnavailable) return;
    setMigrationConfirmation(null);
    return enqueueRepairs(migrationConfirmation.threadIds, migrationConfirmation.target);
  };

  const refreshAutoQueue = useCallback(async () => {
    try {
      const st = await invoke<AutoQueueState>("get_auto_repair_queue");
      setAutoQueue(st);
      if (!st.executing) setRepairProgress(null);
    } catch {
      /* 命令不可用：保持现状 */
    }
  }, []);

  useEffect(() => {
    if (!appInfo) return;
    const st = appInfo.update_status;
    const version = appInfo.available_version;
    if (version && (st === "待安装" || st === "有更新" || st === "需手动下载")) {
      setUpdateBadge({
        version,
        ready: st === "待安装",
        manualOnly: st === "需手动下载",
      });
    } else {
      setUpdateBadge(null);
    }
  }, [appInfo]);

  const handleProviderChangeReport = useCallback((report: ProviderChangeReport) => {
    if (report.enqueued === 0 && report.skipped.length > 0) {
      pendingEnqueueSkipsRef.current = [];
      const skipItems: BatchRepairEntry[] = report.skipped.map((s) => ({
        threadId: s.threadId,
        title: s.title ?? null,
        project: null,
        outcome: "skipped",
        phase: "enqueue",
        details: [s.reason],
      }));
      setBatchSummary({
        title: "未能入队",
        done: 0,
        failed: 0,
        skipped: skipItems.length,
        remaining: 0,
        elapsedMs: 0,
        paused: false,
        items: skipItems,
      });
    } else if (report.enqueued > 0 && report.skipped.length > 0) {
      pendingEnqueueSkipsRef.current = report.skipped;
    } else {
      pendingEnqueueSkipsRef.current = [];
    }
  }, []);

  useEffect(() => {
    void refreshAutoQueue();
    const unlisten = listen("auto-repair-changed", () => void refreshAutoQueue());
    const unlistenBatch = listen<BatchRepairSummary>("auto-repair-batch-finished", ({ payload }) => {
      if (!payload) return;
      const stashedSkips = pendingEnqueueSkipsRef.current;
      pendingEnqueueSkipsRef.current = [];
      const enqueueSkipEntries: BatchRepairEntry[] = stashedSkips.map((s) => ({
        threadId: s.threadId,
        title: s.title ?? null,
        project: null,
        outcome: "skipped",
        phase: "enqueue",
        details: [s.reason],
      }));
      const mergedItems = [...(payload.items ?? []), ...enqueueSkipEntries];
      const merged: BatchRepairSummary = {
        ...payload,
        skipped: (payload.skipped ?? 0) + enqueueSkipEntries.length,
        items: mergedItems,
      };
      setLastBatchThreadIds((payload.items ?? []).map((i) => i.threadId));
      setBatchRefreshSeq((seq) => seq + 1);
      if (mergedItems.length > 0 || merged.paused) {
        setBatchSummary(merged);
      }
      void refreshAutoQueue();
    });
    const unlistenProgress = listen<RepairProgress>("auto-repair-progress", ({ payload }) => {
      setRepairResult(null);
      setRepairProgress(payload);
      const { threadId, ok, skipped } = payload;
      if (!ok && !skipped) return;
      setUnifiedSelected((ids) => ids.filter((id) => id !== threadId));
      if (skipped) return;
      setUnifiedTasks((tasks) => {
        if (!tasks) return null;
        const index = tasks.findIndex((t) => t.threadId === threadId);
        if (index < 0) return tasks;
        const task = tasks[index];
        const remaining = tasks.slice();
        if (task.providerMismatch == null || task.canMigrate === true) {
          remaining.splice(index, 1);
        } else {
          remaining[index] = { ...task, staleRoots: [], lineageBreaks: [], oversizedImages: 0 };
        }
        return remaining;
      });
    });
    const unlistenHidden = listen("panel-hidden", () => {
      setUnifiedTasks(null);
      setMigrationConfirmation(null);
      setUnifiedSelected([]);
      setUnifiedError(null);
      setUnifiedScannedAt(null);
      setRepairResult(null);
      setBatchSummary(null);
      pendingEnqueueSkipsRef.current = [];
      changeRepairInput("");
    });
    const unlistenUpdate = listen("update-availability", () => {
      void (async () => setAppInfo(await invoke<AppInfo>("get_app_info")))();
    });
    const unlistenNavAbout = listen("navigate-about", () => {
      setMigrationConfirmation(null);
      setSettingsTab("about");
    });
    const unlistenCompat = listen<CompatReport>("compat-report-updated", ({ payload }) => {
      setCompatReport(payload);
    });
    const unlistenBalance = listen("balance-updated", () => {
      void refreshBalances();
    });
    const unlistenDisplay = listen<{ mode?: string }>("usage-display-changed", ({ payload }) => {
      if (payload?.mode === "used" || payload?.mode === "left") {
        setUsageDisplay(payload.mode);
      }
    });
    const timer = setInterval(() => void refreshAutoQueue(), 5000);
    return () => {
      clearInterval(timer);
      void unlisten.then((f) => f());
      void unlistenBatch.then((f) => f());
      void unlistenProgress.then((f) => f());
      void unlistenHidden.then((f) => f());
      void unlistenUpdate.then((f) => f());
      void unlistenNavAbout.then((f) => f());
      void unlistenCompat.then((f) => f());
      void unlistenBalance.then((f) => f());
      void unlistenDisplay.then((f) => f());
    };
  }, [refreshAutoQueue, changeRepairInput, refreshBalances]);

  const cancelAutoItem = async (threadId: string) => {
    setAutoQueueError(null);
    try {
      await invoke("cancel_auto_repair_item", { threadId });
    } catch (e) {
      setAutoQueueError(`${e}`);
    }
    void refreshAutoQueue();
  };

  const executeAutoNow = async () => {
    setAutoQueueError(null);
    try {
      await runAutoRepair();
    } catch (e) {
      setAutoQueueError(`${e}`);
    }
    void refreshAutoQueue();
  };

  const loadRepairLog = useCallback(async () => {
    try {
      const res = await invoke<{ records: RepairRecord[] }>("get_repair_history");
      setRepairLog(res.records);
    } catch {
      setRepairLog([]);
    }
  }, []);

  const deleteLogRecord = async (displayIndex: number) => {
    if (!window.confirm("删除这条修复记录？")) return;
    try {
      await invoke("delete_repair_history_record", { index: displayIndex });
    } catch (e) {
      setMessage({ kind: "err", text: `删除记录失败：${e}` });
    }
    void loadRepairLog();
  };

  const clearLog = async () => {
    if (!window.confirm("清空全部修复记录？此操作不可恢复。")) return;
    try {
      await invoke("clear_repair_history");
    } catch (e) {
      setMessage({ kind: "err", text: `清空记录失败：${e}` });
    }
    void loadRepairLog();
  };

  useEffect(() => {
    if (page !== "log") return;
    void loadRepairLog();
  }, [page, loadRepairLog]);

  const running = !!status?.running;

  return (
    <div className="layout">
      <aside className="side">
        <div className="brand">
          <div className="brand-row">
            <img className="brand-icon" src="/favicon.png" alt="Codex Switch" />
            <div className="brand-name">Codex Switch</div>
          </div>
          <div className={`brand-status ${running ? "ok" : "down"}`}>
            <span className="dot" />
            {running ? "代理运行中" : "代理未运行"}
          </div>
          <div className={`brand-status ${autoQueue?.codex_running ? "ok" : "idle"}`}>
            <span className="dot" />
            {autoQueue === null ? "Codex 检测中" : autoQueue.codex_running ? "Codex 运行中" : "Codex 未运行"}
          </div>
          {addr && <div className="brand-addr">{addr}</div>}
        </div>
        <nav className="nav">
          {(
            [
              ["usage", "用量"],
              ["repair", "任务"],
              ["log", "记录"],
            ] as [Page, string][]
          ).map(([key, label]) => (
            <button
              key={key}
              className={`nav-item ${page === key ? "active" : ""}`}
              onClick={() => setPage(key)}
            >
              {label}
            </button>
          ))}
        </nav>
        <div className="side-footer">
          <button
            type="button"
            className="side-settings-btn"
            aria-haspopup="dialog"
            title={
              updateBadge
                ? updateBadge.ready
                  ? `有更新 ${updateBadge.version} 已就绪，可安装`
                  : `有更新 ${updateBadge.version} 可用`
                : "打开设置"
            }
            onClick={() => setSettingsTab("general")}
          >
            <span className="side-settings-left">
              <svg
                width="15"
                height="15"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="1.9"
                strokeLinecap="round"
                strokeLinejoin="round"
                aria-hidden="true"
              >
                <circle cx="12" cy="12" r="3" />
                <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51h.01a1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
              </svg>
              <span>设置</span>
              {updateBadge && <span className="nav-dot side-settings-dot" />}
            </span>
            <span className="side-settings-ver">v{appInfo?.version ?? "1.1.0"}</span>
          </button>
        </div>
      </aside>

      <main className="content">
        {page === "usage" && (
          <UsagePage
            status={status}
            balances={balances}
            entryOrder={rows.map((r) => r.key.trim()).filter(Boolean)}
            usageDisplay={usageDisplay}
            onChangeDisplay={(mode) => void changeUsageDisplay(mode)}
            onRefreshAll={manualRefreshBalances}
            onRefreshEntry={refreshEntryBalance}
            onGoSettings={() => setSettingsTab("entries")}
          />
        )}
        {page === "log" && (
          <RepairLogPage
            records={repairLog}
            query={repairLogQuery}
            setQuery={setRepairLogQuery}
            onDelete={deleteLogRecord}
            onClear={clearLog}
          />
        )}
        {page === "repair" && (
          <RepairPage
            autoQueue={autoQueue}
            autoQueueError={autoQueueError}
            onAutoCancel={cancelAutoItem}
            onAutoExecute={executeAutoNow}
            onOpenLog={() => setPage("log")}
            input={repairInput}
            setInput={changeRepairInput}
            preview={preview}
            onPreview={previewMigration}
            onClosePreview={() => setPreview(null)}
            tasks={unifiedTasks}
            selected={selectedIds}
            selectableIds={selectableIds}
            busy={unifiedBusy}
            scanning={scanning}
            repairProgress={repairProgress}
            repairResult={repairResult}
            error={unifiedError}
            scannedAt={unifiedScannedAt}
            defaultModel={defaultModel}
            defaultProvider={defaultProvider}
            onScan={scanUnified}
            includeArchived={includeArchived}
            setIncludeArchived={setIncludeArchived}
            onToggle={toggleUnifiedTask}
            onToggleAll={toggleAllUnified}
            onRepair={repairUnifiedSelected}
            repairUnavailable={repairUnavailable}
            migrationCount={migrationIds.length}
            migrationConfirmation={migrationConfirmation}
            migrationConfirmEnabled={confirmedSelectionMatches && !repairUnavailable}
            onConfirmMigration={confirmMigration}
            onCancelMigration={() => setMigrationConfirmation(null)}
            compatReport={compatReport}
            compatBusy={compatBusy}
            compatCopied={compatCopied}
            onRunCompatCheck={runCompatCheck}
            onCopyCompatSummary={copyCompatSummary}
            batchRefreshSeq={batchRefreshSeq}
            lastBatchThreadIds={lastBatchThreadIds}
            onProviderChangeReport={handleProviderChangeReport}
          />
        )}
      </main>
      {settingsTab !== null && (
        <SettingsModal
          activeTab={settingsTab}
          onSelectTab={setSettingsTab}
          onClose={() => setSettingsTab(null)}
          updateBadge={updateBadge}
          rows={rows}
          base={base}
          addr={addr}
          saving={saving}
          message={message}
          setMessage={setMessage}
          runtimeInfo={runtimeInfo}
          runtimeError={runtimeError}
          keyStatuses={keyStatuses}
          aggregatedModels={aggregatedModels}
          multiAgentNote={multiAgentNote}
          onRefreshKeys={refreshKeyStatuses}
          onRefreshAggregated={refreshAggregated}
          onPersistConfig={persistConfig}
          onEditUsage={setUsageEdit}
          appInfo={appInfo}
          updateBusy={updateBusy}
          updateMessage={updateMessage}
          onCheckUpdate={checkUpdate}
          onDownloadUpdate={downloadUpdate}
          onInstallUpdate={installUpdate}
          onOpenExternal={openExternal}
          compatReport={compatReport}
          compatBusy={compatBusy}
          compatCopied={compatCopied}
          onRunCompatCheck={runCompatCheck}
          onCopyCompatSummary={copyCompatSummary}
        />
      )}
      {batchSummary && (
        <RepairResultModal
          summary={batchSummary}
          onClose={() => setBatchSummary(null)}
          onOpenLog={() => {
            setBatchSummary(null);
            setPage("log");
          }}
        />
      )}
      {usageEdit !== null && rows[usageEdit] && (
        <UsageDialog
          routeName={rows[usageEdit].key.trim() || `入口 ${usageEdit + 1}`}
          upstream={rows[usageEdit].upstream.trim()}
          initial={rows[usageEdit].balance}
          onApply={(b) => {
            const nextRows = rows.map((r, idx) => (idx === usageEdit ? { ...r, balance: b } : r));
            setUsageEdit(null);
            void persistConfig(nextRows, base, "用量查询配置已保存，代理已重启");
          }}
          onClose={() => setUsageEdit(null)}
        />
      )}
    </div>
  );
}
