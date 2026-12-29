import type {
  BatchRepairEntry,
  ProjectSource,
  TaskSummary,
  UnifiedTask,
} from "./types";

export interface MergedTaskRow {
  threadId: string;
  title: string | null;
  project: string | null;
  modelProvider: string | null;
  model: string | null;
  recentKeyLabel: string | null;
  projectSource: ProjectSource | null;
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

/**
 * 合并当前盘点与最近一次深扫：
 * - inventory 行中归属、项目、cwd、归档等当前事实一律以 inv 为准（null 为有效值，不回退旧 diag）；
 * - 深诊故障项在有 diag 时以 diag 为准，无 diag 时才回退 inv 计数；
 * - 不在 inventory 中的深扫补充行保留并照常展示。
 */
export function mergeInventoryAndDiag(
  inventory: readonly TaskSummary[] | null | undefined,
  tasks: readonly UnifiedTask[] | null | undefined,
): MergedTaskRow[] {
  const diagMap = new Map<string, UnifiedTask>();
  for (const d of tasks ?? []) diagMap.set(d.threadId, d);

  const rows: MergedTaskRow[] = [];
  const seenIds = new Set<string>();
  for (const inv of inventory ?? []) {
    const diag = diagMap.get(inv.threadId) ?? null;
    seenIds.add(inv.threadId);
    rows.push({
      threadId: inv.threadId,
      title: inv.title ?? null,
      project: inv.project ?? null,
      modelProvider: inv.modelProvider ?? null,
      model: inv.model ?? null,
      recentKeyLabel: inv.recentKeyLabel ?? null,
      projectSource: inv.projectSource ?? null,
      parentThreadId: inv.parentThreadId ?? null,
      cwdExists: inv.cwdExists ?? null,
      shardFormat: inv.shardFormat ?? null,
      totalBytes: inv.totalBytes ?? null,
      updatedAt: inv.updatedAt ?? null,
      archived: inv.archived,
      hasComplexCheckpoint: inv.hasComplexCheckpoint,
      isParentOfOthers: inv.isParentOfOthers,
      providerMismatch: diag ? (diag.providerMismatch ?? null) : (inv.providerMismatch ?? null),
      providerIssueKind: diag ? (diag.providerIssueKind ?? null) : (inv.providerIssueKind ?? null),
      modelMismatch: diag ? (diag.modelMismatch ?? null) : (inv.modelMismatch ?? null),
      staleRootsCount: diag ? diag.staleRoots.length : inv.staleRootsCount,
      lineageBreaksCount: diag ? diag.lineageBreaks.length : inv.lineageBreaksCount,
      oversizedImages: diag && !diag.oversizedImagesFromInventory ? diag.oversizedImages : inv.oversizedImages,
      fromInventory: true,
      diag,
      inv,
    });
  }

  for (const diag of tasks ?? []) {
    if (seenIds.has(diag.threadId)) continue;
    rows.push({
      threadId: diag.threadId,
      title: diag.title ?? null,
      project: diag.project ?? null,
      modelProvider: null,
      model: null,
      recentKeyLabel: null,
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
  return rows;
}

type DoneKindsUnion = Required<NonNullable<BatchRepairEntry["kinds"]>>;

const KIND_KEYS: readonly (keyof DoneKindsUnion)[] = [
  "model", "migration", "cwd", "roots", "lineage", "images",
];

/**
 * 按批次事件直接下发的实际结算结果与 item.kinds 更新深扫快照（唯一事实源，不读队列 Map）：
 * - 仅 outcome === "done" 且非入队跳过的项视为执行成功；
 * - 同 threadId 多条 done 的 kinds 做六字段布尔并集（与顺序无关，不依赖后端先归并旧队列）；
 * - 按并集只清理对应已成功修复门类；图片门类 done 时标记回退当前 inventory 计数而非武断清零；
 * - failed/skipped 不并入；item.kinds 缺失项不贡献字段（全缺则并集全 false 保守不清），也不删除深扫条目。
 */
export function applyBatchOutcomesToTasks(
  tasks: UnifiedTask[] | null,
  items: readonly BatchRepairEntry[],
): UnifiedTask[] | null {
  if (!tasks || tasks.length === 0 || items.length === 0) return tasks;
  const doneKinds = new Map<string, DoneKindsUnion>();
  for (const item of items) {
    if (item.phase === "enqueue" || item.outcome !== "done") continue;
    const merged = doneKinds.get(item.threadId) ?? {
      model: false,
      migration: false,
      cwd: false,
      roots: false,
      lineage: false,
      images: false,
    };
    if (item.kinds) {
      for (const key of KIND_KEYS) {
        if (item.kinds[key]) merged[key] = true;
      }
    }
    doneKinds.set(item.threadId, merged);
  }
  if (doneKinds.size === 0) return tasks;

  let changed = false;
  const next = tasks.map((t) => {
    if (!doneKinds.has(t.threadId)) return t;
    const kinds = doneKinds.get(t.threadId);
    if (!kinds) return t;
    const clearModel = kinds.model || kinds.migration;
    const clearProvider = kinds.migration;
    const clearRoots = kinds.roots;
    const clearLineage = kinds.lineage;
    const imagesFallbackToInventory = kinds.images;
    if (!clearModel && !clearProvider && !clearRoots && !clearLineage && !imagesFallbackToInventory) return t;
    changed = true;
    return {
      ...t,
      ...(clearModel ? { modelMismatch: undefined } : {}),
      ...(clearProvider ? { providerMismatch: undefined, providerIssueKind: null } : {}),
      ...(clearRoots ? { staleRoots: [] } : {}),
      ...(clearLineage ? { lineageBreaks: [] } : {}),
      ...(imagesFallbackToInventory ? { oversizedImagesFromInventory: true } : {}),
    };
  });
  return changed ? next : tasks;
}

/** D2 工作目录修复资格（不含排队状态；排队隔离由选择器统一排除）。 */
export function isCwdRepairableTask(t: {
  archived: boolean;
  cwdExists: boolean | null;
  source?: string | null;
}): boolean {
  return !t.archived && t.cwdExists === false && t.source !== "guardian_review";
}

/** 在可勾选作用域内切换单个或多个目标（单行与项目全选共用）。 */
export function toggleTaskSelection(
  prev: readonly string[],
  ids: readonly string[],
  scope: ReadonlySet<string>,
): string[] {
  const scoped = prev.filter((id) => scope.has(id));
  const targets = [...new Set(ids.filter((id) => scope.has(id)))];
  if (targets.length === 0) return [...prev];
  const selected = new Set(scoped);
  return targets.every((id) => selected.has(id))
    ? scoped.filter((id) => !targets.includes(id))
    : [...new Set([...scoped, ...targets])];
}

/** 统一「当前筛选行 + 勾选 + 深扫可修 + 排队」到各动作可用 ID、计数与资格布尔量（保持原有硬门禁口径）。 */
export function deriveTaskSelection(
  rows: readonly MergedTaskRow[],
  selectedIds: readonly string[],
  selectableIds: ReadonlySet<string>,
  queuedIds: ReadonlySet<string>,
) {
  const visibleCheckableIds: string[] = [];
  const visibleRepairableIds: string[] = [];
  for (const row of rows) {
    const isRepairable = !queuedIds.has(row.threadId) && selectableIds.has(row.threadId);
    if (row.fromInventory || isRepairable) visibleCheckableIds.push(row.threadId);
    if (isRepairable) visibleRepairableIds.push(row.threadId);
  }

  const visibleCheckableIdSet = new Set(visibleCheckableIds);
  const effectiveSelectedSet = new Set(selectedIds.filter((id) => visibleCheckableIdSet.has(id)));
  const visibleSelectedRepairIds = visibleRepairableIds.filter((id) => effectiveSelectedSet.has(id));

  const manageSelectedIds: string[] = [];
  const changeProviderSelectedIds: string[] = [];
  const cwdRepairSelectedIds: string[] = [];
  const imageSlimSelectedIds: string[] = [];
  let anyCheckedCount = 0;
  let selectedQueuedCount = 0;

  for (const row of rows) {
    const id = row.threadId;
    if (!effectiveSelectedSet.has(id)) continue;
    const isQueued = queuedIds.has(id);
    anyCheckedCount += 1;
    if (isQueued) selectedQueuedCount += 1;
    if (!isQueued && !row.archived && row.oversizedImages > 0) imageSlimSelectedIds.push(id);
    if (!row.fromInventory) continue;
    manageSelectedIds.push(id);
    if (isQueued) continue;
    changeProviderSelectedIds.push(id);
    const cwdEligible = isCwdRepairableTask({
      archived: row.archived,
      cwdExists: row.cwdExists,
      source: row.inv?.source,
    });
    if (cwdEligible) cwdRepairSelectedIds.push(id);
  }

  return {
    visibleCheckableIds,
    visibleCheckableIdSet,
    visibleCheckableKey: visibleCheckableIds.join("\n"),
    effectiveSelectedSet,
    visibleRepairableIds,
    visibleSelectedRepairIds,
    manageSelectedIds,
    changeProviderSelectedIds,
    cwdRepairSelectedIds,
    cwdRepairEligible:
      cwdRepairSelectedIds.length > 0 && cwdRepairSelectedIds.length === manageSelectedIds.length,
    imageSlimSelectedIds,
    imagePreviewEligible:
      imageSlimSelectedIds.length === 1 && manageSelectedIds.length === 1,
    anyCheckedCount,
    selectedQueuedCount,
    isAllVisuallyChecked:
      visibleCheckableIds.length > 0 && anyCheckedCount === visibleCheckableIds.length,
    isIndeterminate:
      anyCheckedCount > 0 && anyCheckedCount < visibleCheckableIds.length,
  };
}
