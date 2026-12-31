import { useCallback, useEffect, useMemo, useRef, useState, type CSSProperties, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import UsageDialog from "./UsageDialog";
import RepairResultModal from "./components/RepairResultModal";
import SettingsPanel from "./components/SettingsPanel";
import UsagePage from "./pages/UsagePage";
import RepairLogPage from "./pages/RepairLogPage";
import RepairPage from "./pages/RepairPage";
import {
  SETTINGS_NAV,
  emptyConfig,
  selectableTaskIds,
  toConfig,
  toEntryRows,
  type AggregatedModelPreview,
  type ApiKeyStatus,
  type AppInfo,
  type AutoQueueState,
  type BatchRepairEntry,
  type BatchRepairSummary,
  type CompatReport,
  type EntryRow,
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
import { applyBatchOutcomesToTasks } from "./taskMerge";
import { restoreReturnFocus, type FocusTargetLike } from "./focusRestore";
import { hasActiveModalTrap } from "./focusTrap";
import {
  SIDEBAR_DEFAULT_WIDTH,
  SIDEBAR_KEY_STEP,
  SIDEBAR_STORAGE_KEY,
  clampExplicitWidth,
  parseStoredSidebarWidth,
  resolveSidebarWidth,
} from "./sidebarLayout";

function readInitialSidebarPref(): number {
  if (typeof window === "undefined") return SIDEBAR_DEFAULT_WIDTH;
  try {
    return parseStoredSidebarWidth(window.localStorage?.getItem(SIDEBAR_STORAGE_KEY) ?? null) ?? SIDEBAR_DEFAULT_WIDTH;
  } catch {
    return SIDEBAR_DEFAULT_WIDTH;
  }
}

function readViewportWidth(): number {
  return typeof window !== "undefined" && Number.isFinite(window.innerWidth) && window.innerWidth > 0
    ? window.innerWidth
    : 1200;
}

const CHILD_DIALOG_SELECTOR = 'dialog[open], [role="dialog"], .modal-overlay';
const REPAIR_LOG_PAGE_SIZE = 8;
import "./App.css";

interface UpdateBadge {
  version: string;
  ready: boolean;
  manualOnly: boolean;
}

function deriveUpdateBadge(appInfo: AppInfo | null): UpdateBadge | null {
  if (!appInfo) return null;
  const st = appInfo.update_status;
  const version = appInfo.available_version;
  if (version && (st === "待安装" || st === "有更新" || st === "需手动下载")) {
    return {
      version,
      ready: st === "待安装",
      manualOnly: st === "需手动下载",
    };
  }
  return null;
}

export default function App() {
  const [page, setPage] = useState<Page>("usage");
  const [settingsTab, setSettingsTab] = useState<SettingsTab | null>(null);
  const [usageEdit, setUsageEdit] = useState<number | null>(null);
  const [sidebarPref, setSidebarPref] = useState<number>(readInitialSidebarPref);
  const [viewportWidth, setViewportWidth] = useState<number>(readViewportWidth);
  const [sidebarDragging, setSidebarDragging] = useState(false);
  const sidebarDragRef = useRef<{ pointerId: number; startX: number; startWidth: number } | null>(null);
  const sidebar = resolveSidebarWidth(sidebarPref, viewportWidth);

  useEffect(() => {
    if (typeof window === "undefined") return;
    const w = window;
    const onResize = () => setViewportWidth(w.innerWidth);
    w.addEventListener("resize", onResize);
    return () => w.removeEventListener("resize", onResize);
  }, []);

  const applyExplicitSidebarWidth = (raw: number) => {
    const next = clampExplicitWidth(raw, viewportWidth);
    if (next === sidebar.width) return;
    setSidebarPref(next);
    if (typeof window !== "undefined") {
      try {
        window.localStorage?.setItem(SIDEBAR_STORAGE_KEY, String(next));
      } catch {
        /* localStorage 不可用时仅保留会话内宽度 */
      }
    }
  };

  const resetSidebarWidth = () => {
    sidebarDragRef.current = null;
    setSidebarDragging(false);
    setSidebarPref(SIDEBAR_DEFAULT_WIDTH);
    if (typeof window !== "undefined") {
      try {
        window.localStorage?.setItem(SIDEBAR_STORAGE_KEY, String(SIDEBAR_DEFAULT_WIDTH));
      } catch {
        /* 忽略存储失败 */
      }
    }
  };

  const settingsOpenRef = useRef(false);
  const returnPageRef = useRef<Page>(page);
  const pageRef = useRef<Page>(page);
  const returnFocusRef = useRef<FocusTargetLike | null>(null);
  const sideSettingsBtnRef = useRef<HTMLButtonElement>(null);
  const backBtnRef = useRef<HTMLButtonElement>(null);
  const prevSettingsOpenRef = useRef(false);
  const [lastSettingsTab, setLastSettingsTab] = useState<SettingsTab>("general");
  const [settingsEverOpened, setSettingsEverOpened] = useState(false);

  useEffect(() => {
    pageRef.current = page;
  }, [page]);

  const openSettings = useCallback((tab: SettingsTab) => {
    // 子弹窗打开期间忽略外部切分类（含托盘 navigate-about），防止弹窗被藏进 inert pane 形成不可见焦点陷阱。
    if (settingsOpenRef.current && hasActiveModalTrap()) return;
    if (!settingsOpenRef.current) {
      settingsOpenRef.current = true;
      returnPageRef.current = pageRef.current;
      if (typeof document !== "undefined") {
        returnFocusRef.current = document.activeElement as FocusTargetLike | null;
      }
      setSettingsEverOpened(true);
    }
    setLastSettingsTab(tab);
    setSettingsTab(tab);
  }, []);

  const closeSettings = useCallback(() => {
    if (!settingsOpenRef.current) return;
    settingsOpenRef.current = false;
    setUsageEdit(null);
    setPage(returnPageRef.current);
    setSettingsTab(null);
  }, []);

  useEffect(() => {
    const isOpen = settingsTab !== null;
    if (!prevSettingsOpenRef.current && isOpen) {
      backBtnRef.current?.focus({ preventScroll: true });
    } else if (prevSettingsOpenRef.current && !isOpen) {
      restoreReturnFocus(
        returnFocusRef.current,
        sideSettingsBtnRef.current,
        typeof document !== "undefined" ? document.body : undefined,
      );
    }
    prevSettingsOpenRef.current = isOpen;
  }, [settingsTab]);

  const handleLayoutKeyDown = useCallback((e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (e.key !== "Escape" || !settingsOpenRef.current || e.defaultPrevented) return;
    const target = e.target as HTMLElement | null;
    const inChildDialog = Boolean(
      target && typeof target.closest === "function" && target.closest(CHILD_DIALOG_SELECTOR),
    );
    const hasChildDialog =
      typeof document !== "undefined" && typeof document.querySelector === "function"
        ? Boolean(document.querySelector(CHILD_DIALOG_SELECTOR))
        : false;
    if (inChildDialog || hasChildDialog) return;
    e.preventDefault();
    e.stopPropagation();
    closeSettings();
  }, [closeSettings]);

  const handleSettingsNavKeyDown = useCallback((e: ReactKeyboardEvent<HTMLElement>) => {
    const key = e.key;
    if (key !== "ArrowDown" && key !== "ArrowUp" && key !== "Home" && key !== "End") return;
    const buttons = Array.from(e.currentTarget.querySelectorAll<HTMLButtonElement>(".settings-nav-item"));
    if (buttons.length === 0) return;
    const currentIdx = buttons.indexOf(e.target as HTMLButtonElement);
    let nextIdx = 0;
    if (key === "ArrowDown") {
      nextIdx = currentIdx < 0 ? 0 : (currentIdx + 1) % buttons.length;
    } else if (key === "ArrowUp") {
      nextIdx = currentIdx < 0 ? buttons.length - 1 : (currentIdx - 1 + buttons.length) % buttons.length;
    } else if (key === "End") {
      nextIdx = buttons.length - 1;
    }
    e.preventDefault();
    e.stopPropagation();
    buttons[nextIdx]?.focus?.();
    const nextTab = SETTINGS_NAV[nextIdx]?.[0];
    if (nextTab) openSettings(nextTab);
  }, [openSettings]);
  const [status, setStatus] = useState<Status | null>(null);
  const [balances, setBalances] = useState<RouteBalance[]>([]);
  const [usageDisplay, setUsageDisplay] = useState<UsageDisplay>("used");
  const [appInfo, setAppInfo] = useState<AppInfo | null>(null);
  const updateBadge = useMemo(() => deriveUpdateBadge(appInfo), [appInfo]);
  const [updateBusy, setUpdateBusy] = useState(false);
  const [updateMessage, setUpdateMessage] = useState<string | null>(null);
  const [updateMessageKind, setUpdateMessageKind] = useState<"ok" | "err">("ok");
  const showUpdateMessage = (text: string | null, kind: "ok" | "err" = "ok") => {
    setUpdateMessage(text);
    setUpdateMessageKind(kind);
  };
  const [compatReport, setCompatReport] = useState<CompatReport | null>(null);
  const [compatBusy, setCompatBusy] = useState(false);
  const [compatCopied, setCompatCopied] = useState(false);

  // 设置页状态
  const [rows, setRows] = useState<EntryRow[]>([]);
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
  const scanSeqRef = useRef(0);
  const scanInFlightRef = useRef(false);
  const submittingRepairs = useRef(false);
  const [unifiedTasks, setUnifiedTasks] = useState<UnifiedTask[] | null>(null);
  const [unifiedBusy, setUnifiedBusy] = useState(false);
  const [scanning, setScanning] = useState(false);
  const [repairProgress, setRepairProgress] = useState<RepairProgress | null>(null);
  const [unifiedError, setUnifiedError] = useState<string | null>(null);
  const [unifiedScannedAt, setUnifiedScannedAt] = useState<string | null>(null);
  const [autoQueue, setAutoQueue] = useState<AutoQueueState | null>(null);
  const [autoQueueError, setAutoQueueError] = useState<string | null>(null);
  const [batchSummary, setBatchSummary] = useState<BatchRepairSummary | null>(null);
  const [batchRefreshSeq, setBatchRefreshSeq] = useState(0);
  const [panelHiddenSeq, setPanelHiddenSeq] = useState(0);
  const [lastBatchThreadIds, setLastBatchThreadIds] = useState<string[]>([]);
  const pendingEnqueueSkipsRef = useRef<ProviderChangeSkip[]>([]);
  const [repairLog, setRepairLog] = useState<RepairRecord[] | null>(null);
  const [repairLogLoadingMore, setRepairLogLoadingMore] = useState(false);
  const [repairLogHasMore, setRepairLogHasMore] = useState(false);
  const [repairLogTotal, setRepairLogTotal] = useState<number | null>(null);
  const [repairLogError, setRepairLogError] = useState<string | null>(null);
  const repairLogSeqRef = useRef(0);
  const repairLogViewIdRef = useRef<number | null>(null);
  const repairLogNextStartRef = useRef<number | null>(null);
  const repairLogInFlightRef = useRef<Promise<boolean> | null>(null);
  const [repairLogQuery, setRepairLogQuery] = useState("");
  const [defaultModel, setDefaultModel] = useState<string | null>(null);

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
        showUpdateMessage(`读取应用信息失败：${e}`, "err");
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
    showUpdateMessage(null);
    try {
      const result = await invoke<AppInfo>("check_update");
      setAppInfo(result);
      showUpdateMessage(result.update_note, result.update_status === "检查失败" ? "err" : "ok");
    } catch (e) {
      showUpdateMessage(`检查更新失败：${e}`, "err");
    } finally {
      setUpdateBusy(false);
    }
  };

  const openExternal = async (url: string) => {
    try {
      await invoke("open_external_url", { url });
    } catch (e) {
      showUpdateMessage(`打开链接失败：${e}`, "err");
    }
  };

  const downloadUpdate = async () => {
    setUpdateBusy(true);
    try {
      const result = await invoke<AppInfo>("update_download");
      setAppInfo(result);
      showUpdateMessage(result.update_note, result.update_status === "检查失败" ? "err" : "ok");
    } catch (e) {
      showUpdateMessage(`下载更新失败：${e}`, "err");
    } finally {
      setUpdateBusy(false);
    }
  };

  const installUpdate = async () => {
    setUpdateBusy(true);
    try {
      await invoke("update_install");
    } catch (e) {
      showUpdateMessage(`安装更新失败：${e}`, "err");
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
  const selectableIds = selectableTaskIds(unifiedTasks ?? [], autoQueue);

  const changeRepairInput = useCallback((value: string) => {
    if (previewRequest.current) previewRequest.current.stale = true;
    setPreview((state) => (state === "loading" ? state : null));
    setRepairInput(value);
  }, []);

  const previewMigration = async (targetInput?: string) => {
    const input = (targetInput ?? repairInput).trim();
    if (!input) {
      setUnifiedError("请先指定任务 ID 或深链，再进行迁移预检");
      return;
    }
    if (unifiedBusy || autoQueue?.executing || repairProgress || previewRequest.current) return;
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

  const scanUnified = async (
    single: boolean,
    includeArchived = false,
    targetInput?: string,
  ): Promise<UnifiedTask[] | null> => {
    const trimmedTarget = (targetInput ?? repairInput).trim();
    if (single && !trimmedTarget) {
      setUnifiedError("请先输入任务 ID 或深链，空输入不会执行全量诊断");
      return null;
    }
    const seq = ++scanSeqRef.current;
    scanInFlightRef.current = true;
    setUnifiedBusy(true);
    setScanning(true);
    setUnifiedError(null);
    try {
      const res = await invoke<UnifiedScanReport>("scan_unified", {
        input: single ? trimmedTarget : null,
        includeArchived,
      });
      if (seq !== scanSeqRef.current) return null;
      setUnifiedTasks(res.tasks);
      setDefaultModel(res.default_model);
      setUnifiedScannedAt(
        new Date().toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" }),
      );
      return res.tasks;
    } catch (e) {
      if (seq !== scanSeqRef.current) return null;
      setUnifiedError(`${e}`);
      return null;
    } finally {
      if (seq === scanSeqRef.current) {
        scanInFlightRef.current = false;
        setUnifiedBusy(false);
        setScanning(false);
      }
    }
  };

  const runAutoRepair = async () => {
    await invoke("execute_auto_repair_now");
  };

  const repairUnavailable =
    unifiedBusy ||
    preview === "loading" ||
    Boolean(autoQueue?.executing || autoQueue?.recovery_required || repairProgress);

  const enqueueRepairs = async (threadIds: string[]): Promise<boolean> => {
    if (repairUnavailable || submittingRepairs.current || threadIds.length === 0) return false;
    submittingRepairs.current = true;
    setUnifiedBusy(true);
    setUnifiedError(null);
    try {
      const { enqueued } = await invoke<{ enqueued: number }>("enqueue_unified_repairs", {
        threadIds,
      });
      if (enqueued === 0) {
        setUnifiedError("没有任务入队，请重新扫描任务状态。");
        return false;
      }
      if (enqueued < threadIds.length) {
        setUnifiedError(`已处理 ${enqueued} / ${threadIds.length} 个任务的入队请求，请重新扫描查看剩余任务。`);
      }
      if (!autoQueue?.codex_running) {
        try {
          await runAutoRepair();
        } catch {
          /* 队列由后台 tick 接管 */
        }
      }
      return true;
    } catch (e) {
      setUnifiedError(`${e}`);
      return false;
    } finally {
      submittingRepairs.current = false;
      setUnifiedBusy(false);
      void refreshAutoQueue();
    }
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
      const items = payload.items ?? [];
      setUnifiedTasks((prev) => applyBatchOutcomesToTasks(prev, items));
      const mergedItems = [...items, ...enqueueSkipEntries];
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
      setRepairProgress(payload);
    });
    const unlistenHidden = listen("panel-hidden", () => {
      scanSeqRef.current += 1;
      repairLogSeqRef.current += 1;
      setUnifiedTasks(null);
      setUnifiedError(null);
      setUnifiedScannedAt(null);
      setScanning(false);
      if (scanInFlightRef.current) {
        scanInFlightRef.current = false;
        setUnifiedBusy(false);
      }
      setBatchSummary(null);
      pendingEnqueueSkipsRef.current = [];
      setPanelHiddenSeq((seq) => seq + 1);
      changeRepairInput("");
    });
    const unlistenUpdate = listen("update-availability", () => {
      void (async () => setAppInfo(await invoke<AppInfo>("get_app_info")))();
    });
    const unlistenNavAbout = listen("navigate-about", () => {
      openSettings("about");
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
  }, [refreshAutoQueue, changeRepairInput, refreshBalances, openSettings]);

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

  const fetchNextRepairLogBatch = useCallback((): Promise<boolean> => {
    if (repairLogInFlightRef.current) return repairLogInFlightRef.current;
    const start = repairLogNextStartRef.current;
    const viewId = repairLogViewIdRef.current;
    if (start === null || viewId === null) return Promise.resolve(false);
    const seq = repairLogSeqRef.current;

    const task = (async (): Promise<boolean> => {
      setRepairLogError(null);
      setRepairLogLoadingMore(true);
      try {
        const pageRes: { records: RepairRecord[]; viewId: number; nextStart: number | null; total: number } =
          await invoke("get_repair_history_page", { viewId, start, limit: REPAIR_LOG_PAGE_SIZE });
        if (repairLogSeqRef.current !== seq) return false;
        if (pageRes.viewId !== viewId) {
          setRepairLogError("记录列表视图已变化，请重新加载");
          return false;
        }
        const items = pageRes.records ?? [];
        const nextStart = pageRes.nextStart;
        if (nextStart !== null && nextStart <= start) {
          setRepairLogError("记录游标未前进，已停止加载");
          return false;
        }
        setRepairLog((prev) => [...(prev ?? []), ...items]);
        setRepairLogTotal(pageRes.total ?? null);
        repairLogNextStartRef.current = nextStart;
        setRepairLogHasMore(nextStart !== null);
        return true;
      } catch (e) {
        if (repairLogSeqRef.current === seq) setRepairLogError(`${e}`);
        return false;
      } finally {
        if (repairLogSeqRef.current === seq) setRepairLogLoadingMore(false);
      }
    })();

    repairLogInFlightRef.current = task;
    void task.finally(() => {
      if (repairLogInFlightRef.current === task) repairLogInFlightRef.current = null;
    });
    return task;
  }, []);

  const handleLoadMoreLog = useCallback(() => {
    void fetchNextRepairLogBatch();
  }, [fetchNextRepairLogBatch]);

  const loadRepairLog = useCallback(async () => {
    const seq = ++repairLogSeqRef.current;
    // 新首屏代次不等待旧代次挂起请求；旧请求完成后因代次不符自行丢弃
    repairLogInFlightRef.current = null;
    repairLogViewIdRef.current = null;
    repairLogNextStartRef.current = null;
    setRepairLogHasMore(false);
    setRepairLogError(null);
    setRepairLogLoadingMore(true);
    let firstPage: { records: RepairRecord[]; viewId: number; nextStart: number | null; total: number };
    try {
      firstPage = await invoke("get_repair_history_page", { start: 0, limit: REPAIR_LOG_PAGE_SIZE });
    } catch (e) {
      if (repairLogSeqRef.current === seq) {
        setRepairLogError(`${e}`);
        setRepairLogLoadingMore(false);
      }
      return;
    }
    if (repairLogSeqRef.current !== seq) return;
    setRepairLog(firstPage.records ?? []);
    setRepairLogTotal(firstPage.total ?? firstPage.records?.length ?? 0);
    repairLogViewIdRef.current = firstPage.viewId;
    repairLogNextStartRef.current = firstPage.nextStart;
    setRepairLogHasMore(firstPage.nextStart !== null);
    setRepairLogLoadingMore(false);
  }, []);

  const retryRepairLog = useCallback(() => {
    if (repairLogViewIdRef.current !== null && repairLogNextStartRef.current !== null) {
      // 追加失败：保留已显示记录，从断点游标继续下一批（单在途由 fetchNext 去重）
      void fetchNextRepairLogBatch();
      return;
    }
    void loadRepairLog();
  }, [fetchNextRepairLogBatch, loadRepairLog]);

  // 搜索激活时按完整快照过滤：后台顺序单批补齐（不阻塞输入、不清空已显示列表），未补齐前不展示最终无匹配
  useEffect(() => {
    if (page !== "log" || !repairLogQuery.trim() || !repairLogHasMore) return;
    let cancelled = false;
    const seq = repairLogSeqRef.current;
    void (async () => {
      while (!cancelled && repairLogSeqRef.current === seq && repairLogNextStartRef.current !== null) {
        const ok = await fetchNextRepairLogBatch();
        if (!ok || cancelled || repairLogSeqRef.current !== seq) break;
        await new Promise<void>((resolve) => setTimeout(resolve, 0));
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [page, repairLogQuery, repairLogHasMore, fetchNextRepairLogBatch]);

  const deleteLogRecord = async (displayIndex: number) => {
    if (!window.confirm("删除这条修复记录？")) return;
    repairLogSeqRef.current += 1;
    setRepairLogLoadingMore(false);
    setRepairLogHasMore(false);
    try {
      await invoke("delete_repair_history_record", { index: displayIndex });
    } catch (e) {
      setMessage({ kind: "err", text: `删除记录失败：${e}` });
    }
    void loadRepairLog();
  };

  const clearLog = async () => {
    if (!window.confirm("清空全部修复记录？此操作不可恢复。")) return;
    repairLogSeqRef.current += 1;
    setRepairLogLoadingMore(false);
    setRepairLogHasMore(false);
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
  }, [page, loadRepairLog, panelHiddenSeq]);

  useEffect(() => {
    return () => {
      repairLogSeqRef.current += 1;
    };
  }, []);

  const running = !!status?.running;

  return (
    <div className="layout" style={{ "--side-width": `${sidebar.width}px` } as CSSProperties} onKeyDown={handleLayoutKeyDown}>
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
                {settingsTab === null ? (
          <>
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
                ref={sideSettingsBtnRef}
                type="button"
                className="side-settings-btn"
                title={
                  updateBadge
                    ? updateBadge.ready
                      ? `有更新 ${updateBadge.version} 已就绪，可安装`
                      : `有更新 ${updateBadge.version} 可用`
                    : "打开设置"
                }
                onClick={() => openSettings("general")}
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
          </>
        ) : (
          <>
            <button
              ref={backBtnRef}
              type="button"
              className="side-back-btn"
              autoFocus
              onClick={closeSettings}
            >
              ←返回应用
            </button>
            <nav className="settings-side-nav" aria-label="设置分类" onKeyDown={handleSettingsNavKeyDown}>
              {SETTINGS_NAV.map(([key, label]) => (
                <button
                  key={key}
                  type="button"
                  data-tab={key}
                  className={`settings-nav-item ${settingsTab === key ? "active" : ""}`}
                  aria-current={settingsTab === key ? "page" : undefined}
                  onClick={() => openSettings(key)}
                >
                  <span>{label}</span>
                  {key === "about" && updateBadge && (
                    <span
                      className="nav-dot"
                      title={
                        updateBadge.ready
                          ? `有更新 ${updateBadge.version} 已就绪，可安装`
                          : `有更新 ${updateBadge.version} 可用`
                      }
                    />
                  )}
                </button>
              ))}
            </nav>
          </>
        )}
      </aside>
      <div
        className={sidebarDragging ? "side-resizer active" : "side-resizer"}
        role="separator"
        aria-orientation="vertical"
        aria-label="调整侧栏宽度"
        aria-valuemin={sidebar.min}
        aria-valuemax={sidebar.max}
        aria-valuenow={sidebar.width}
        aria-valuetext={`侧栏宽度 ${sidebar.width} 像素`}
        title="拖动调整侧栏宽度，双击复位 400，左右方向键微调"
        tabIndex={0}
        onPointerDown={(e) => {
          if (e.button !== 0) return;
          e.preventDefault();
          sidebarDragRef.current = { pointerId: e.pointerId, startX: e.clientX, startWidth: sidebar.width };
          setSidebarDragging(true);
          try {
            e.currentTarget.setPointerCapture(e.pointerId);
          } catch {
            /* 模拟环境或不支持 capture 时忽略 */
          }
        }}
        onPointerMove={(e) => {
          const drag = sidebarDragRef.current;
          if (!drag || drag.pointerId !== e.pointerId) return;
          applyExplicitSidebarWidth(drag.startWidth + (e.clientX - drag.startX));
        }}
        onPointerUp={(e) => {
          const drag = sidebarDragRef.current;
          if (!drag || drag.pointerId !== e.pointerId) return;
          sidebarDragRef.current = null;
          setSidebarDragging(false);
          try {
            e.currentTarget.releasePointerCapture(e.pointerId);
          } catch {
            /* 忽略已释放 capture */
          }
        }}
        onPointerCancel={(e) => {
          const drag = sidebarDragRef.current;
          if (!drag || drag.pointerId !== e.pointerId) return;
          sidebarDragRef.current = null;
          setSidebarDragging(false);
          try {
            e.currentTarget.releasePointerCapture(e.pointerId);
          } catch {
            /* 忽略已释放 capture */
          }
        }}
        onLostPointerCapture={() => {
          if (!sidebarDragRef.current) return;
          sidebarDragRef.current = null;
          setSidebarDragging(false);
        }}
        onDoubleClick={(e) => {
          e.preventDefault();
          resetSidebarWidth();
        }}
        onKeyDown={(e) => {
          if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
          e.preventDefault();
          const delta = e.key === "ArrowRight" ? SIDEBAR_KEY_STEP : -SIDEBAR_KEY_STEP;
          applyExplicitSidebarWidth(sidebar.width + delta);
        }}
      />

      <div className="workspace-host">
        <main
          className={settingsTab !== null ? "content workspace-suspended" : "content"}
          data-workspace="main"
          inert={settingsTab !== null}
          aria-hidden={settingsTab !== null}
        >

          {page === "usage" && (
            <UsagePage
              status={status}
              balances={balances}
              entryOrder={rows.map((r) => r.key.trim()).filter(Boolean)}
              usageDisplay={usageDisplay}
              onChangeDisplay={(mode) => void changeUsageDisplay(mode)}
              onRefreshAll={manualRefreshBalances}
              onRefreshEntry={refreshEntryBalance}
              onGoSettings={() => openSettings("entries")}
            />
          )}
          {page === "log" && (
            <RepairLogPage
              records={repairLog}
              query={repairLogQuery}
              setQuery={setRepairLogQuery}
              onDelete={deleteLogRecord}
              onClear={clearLog}
              loadingMore={repairLogLoadingMore}
              total={repairLogTotal}
              loadError={repairLogError}
              onRetryLoad={retryRepairLog}
              hasMore={repairLogHasMore}
              onLoadMore={handleLoadMoreLog}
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
              selectableIds={selectableIds}
              busy={unifiedBusy}
              scanning={scanning}
              repairProgress={repairProgress}
              error={unifiedError}
              scannedAt={unifiedScannedAt}
              defaultModel={defaultModel}
              onScan={scanUnified}
              onRepairSelected={enqueueRepairs}
              onRefreshQueue={refreshAutoQueue}
              repairUnavailable={repairUnavailable}
              compatReport={compatReport}
              compatBusy={compatBusy}
              compatCopied={compatCopied}
              onRunCompatCheck={runCompatCheck}
              onCopyCompatSummary={copyCompatSummary}
              batchRefreshSeq={batchRefreshSeq}
              panelHiddenSeq={panelHiddenSeq}
              lastBatchThreadIds={lastBatchThreadIds}
              onProviderChangeReport={handleProviderChangeReport}
            />
          )}
        </main>
        {settingsEverOpened && (
          <main
            id="settings-workspace"
            className={settingsTab === null ? "content settings-workspace workspace-suspended" : "content settings-workspace"}
            data-workspace="settings"
            aria-label="设置工作区"
            inert={settingsTab === null}
            aria-hidden={settingsTab === null}
          >
            <SettingsPanel
              activeTab={settingsTab ?? lastSettingsTab}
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
              updateMessageKind={updateMessageKind}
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
          </main>
        )}
      </div>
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
