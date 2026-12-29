import type { BalanceCfg } from "./UsageDialog";
import { canonicalReasoningLevels, fallbackReasoningLevel, normalizeModelReasoning } from "./reasoning";

// ---------- 入口与配置类型 ----------

export type Preset = "kimi" | "glm" | "deepseek" | "generic";
export type ImageMultiToolMode = "textify_all" | "keep_latest" | "passthrough";
export type ProjectSource = "assignment" | "state_db" | "parent";

export interface CompatOverrides {
  multi_image_tool_mode?: ImageMultiToolMode | null;
  image_slim_threshold_mb?: number | null;
  image_slim_keep_recent?: number | null;
  strip_encrypted_reasoning?: boolean | null;
  web_search?: string | null;
  web_search_note_max?: number | null;
  orphan_header?: boolean | null;
}

export interface EntryModel {
  id: string;
  display_name?: string | null;
  context_window?: number | null;
  default_reasoning_level?: string | null;
  supported_reasoning_levels?: string[] | null;
  input_modalities?: string[] | null;
}

export interface EntryKeyMeta {
  id: string;
  label: string;
  enabled: boolean;
  priority: number;
}

export interface PoolKeyStatus {
  keyId: string;
  configured: boolean;
  masked: string | null;
}

export const DEFAULT_ENTRY_KEY_META: EntryKeyMeta = {
  id: "default",
  label: "默认 Key",
  enabled: true,
  priority: 0,
};

export const KEY_POOL_POLICY_TEXT =
  "月额度重置优先，5h/周用于调控；活跃会话稳定，空闲30分钟后重选；仅明确配额错误且未输出时切换一次。";

export function normalizeKeyMetaList(keys: readonly EntryKeyMeta[]): EntryKeyMeta[] {
  const seen = new Set<string>();
  const out: EntryKeyMeta[] = [];
  for (const raw of keys) {
    const id = String(raw?.id ?? "").trim();
    if (!id || seen.has(id)) continue;
    seen.add(id);
    out.push({
      id,
      label: String(raw.label ?? "").trim() || id,
      enabled: raw.enabled !== false,
      priority: Number.isFinite(raw.priority) ? Math.floor(raw.priority) : 0,
    });
  }
  return out;
}

/** 无 keys 元数据时视作旧单 Key 默认行；显式空数组保持空数组（允许清空池行）。 */
export function effectiveEntryKeys(keys?: EntryKeyMeta[] | null): EntryKeyMeta[] {
  if (keys == null) return [{ ...DEFAULT_ENTRY_KEY_META }];
  return normalizeKeyMetaList(keys);
}

/** 生成稳定唯一 Key id（key-2 / key-3…，跳过已有及会话内曾用过的 id）。 */
export function nextKeyPoolId(usedIds: Iterable<string>): string {
  const used = new Set(usedIds);
  let seq = 2;
  while (used.has(`key-${seq}`)) seq += 1;
  return `key-${seq}`;
}

export interface UpstreamEntry {
  display_name: string;
  enabled: boolean;
  preset?: Preset | null;
  upstream: string;
  models: EntryModel[];
  compat: CompatOverrides;
  balance?: BalanceCfg | null;
  keys?: EntryKeyMeta[];
}

export type UsageDisplay = "used" | "left";

export interface ShimConfig {
  listen: string;
  log_level: string;
  log_file: string;
  entries?: Record<string, UpstreamEntry>;
  entry_order?: string[];
  retired_entry_keys?: string[];
  orphan_header: boolean;
  image_slim_threshold_mb?: number;
  image_slim_keep_recent?: number;
  usage_display?: UsageDisplay;
}

export interface ApiKeyStatus {
  configured: boolean;
  mask: string | null;
  storage: string;
}

export interface AggregatedModelPreview {
  id: string;
  real_model: string;
  display_name: string;
  entry_key: string;
  entry_display_name: string;
  preset: string;
  context_window: number;
}

export interface DesktopApplyResult {
  catalog_path: string;
  catalog_backup: string | null;
  config_path: string | null;
  config_backup: string | null;
  model_count: number;
  config_updated: boolean;
  multi_agent_note: string;
}

export interface FetchedModel {
  id: string;
  ownedBy?: string | null;
  contextWindow?: number | null;
  supportedReasoningLevels?: string[] | null;
  defaultReasoningLevel?: string | null;
  inputModalities?: string[] | null;
}

export interface FetchModelsResult {
  url_used: string;
  models: FetchedModel[];
  metadataAvailable?: boolean;
  metadataEnriched?: boolean;
}

export const PRESET_META: Record<
  Preset,
  { label: string; badgeClass: string; defaultUpstream: string; defaultDisplayName: string }
> = {
  deepseek: {
    label: "DeepSeek",
    badgeClass: "preset-deepseek",
    defaultUpstream: "https://api.deepseek.com",
    defaultDisplayName: "DeepSeek",
  },
  kimi: {
    label: "Kimi",
    badgeClass: "preset-kimi",
    defaultUpstream: "https://api.kimi.com/coding/v1",
    defaultDisplayName: "Kimi",
  },
  glm: {
    label: "GLM",
    badgeClass: "preset-glm",
    defaultUpstream: "https://open.bigmodel.cn/api/v1",
    defaultDisplayName: "GLM",
  },
  generic: {
    label: "通用",
    badgeClass: "preset-generic",
    defaultUpstream: "",
    defaultDisplayName: "",
  },
};

/** 推断当前实际生效的预设（与后端 `balance::detect` / `Preset::from_upstream` 对齐）。 */
export function inferEffectivePreset(preset: Preset | "", upstream: string): Preset {
  if (preset) return preset;
  const host = (upstream.split("://")[1] ?? "").split("/")[0].toLowerCase();
  if (host === "api.deepseek.com") return "deepseek";
  if (host === "api.kimi.com" || host === "api.moonshot.cn") return "kimi";
  if (host === "open.bigmodel.cn") return "glm";
  return "generic";
}

/** 合并模型选择结果：保留既有模型的 display_name / context_window 等元数据，仅增删勾选变化项。 */
export function mergeSelectedModels(existing: EntryModel[], selectedIds: string[], fetchedModels: FetchedModel[] = []): EntryModel[] {
  const existingMap = new Map<string, EntryModel>();
  for (const m of existing) {
    const id = m.id.trim();
    if (id) existingMap.set(id, { ...m, id });
  }
  const metadataMap = new Map(fetchedModels.map((model) => [model.id, model]));
  const seen = new Set<string>();
  const out: EntryModel[] = [];
  for (const rawId of selectedIds) {
    const id = rawId.trim();
    if (!id || seen.has(id)) continue;
    seen.add(id);
    const metadata = metadataMap.get(id);
    if (existingMap.has(id)) {
      const current = existingMap.get(id)!;
      // 拉取元数据只补空字段，绝不覆盖用户已配置的字段。
      const filled = { ...current };
      if ((filled.context_window == null || filled.context_window <= 0) && metadata?.contextWindow != null) {
        filled.context_window = metadata.contextWindow;
      }
      if (!filled.supported_reasoning_levels?.length && metadata?.supportedReasoningLevels?.length) {
        filled.supported_reasoning_levels = canonicalReasoningLevels(metadata.supportedReasoningLevels);
      }
      if (!filled.default_reasoning_level) {
        const nextDefault = fallbackReasoningLevel(
          filled.supported_reasoning_levels,
          metadata?.defaultReasoningLevel,
        );
        if (nextDefault) filled.default_reasoning_level = nextDefault;
      }
      if (!filled.input_modalities?.length && metadata?.inputModalities?.length) {
        filled.input_modalities = [...metadata.inputModalities];
      }
      out.push(filled);
      continue;
    }
    const supportedLevels = canonicalReasoningLevels(metadata?.supportedReasoningLevels);
    const model: EntryModel = {
      id,
      display_name: null,
      context_window: metadata?.contextWindow ?? null,
    };
    if (supportedLevels) model.supported_reasoning_levels = supportedLevels;
    const defaultLevel = fallbackReasoningLevel(supportedLevels, metadata?.defaultReasoningLevel);
    if (defaultLevel) model.default_reasoning_level = defaultLevel;
    if (metadata?.inputModalities != null) model.input_modalities = [...metadata.inputModalities];
    out.push(model);
  }
  return out;
}

// ---------- 运行状态与统计 ----------

export interface EntryStats {
  requests: number;
  rewritten_requests: number;
  status_4xx: number;
  status_5xx: number;
  upstream_errors: number;
  last_request_ms: number;
  last_error_status?: number | null;
  last_error_summary?: string | null;
}

export interface Status {
  running: boolean;
  addr?: string;
  stats?: {
    requests: number;
    rewritten_requests: number;
    upstream_errors: number;
    entry_stats?: Record<string, EntryStats>;
  };
}

export interface AppInfo {
  version: string;
  product: string;
  repository: string;
  update_source: string;
  update_status: string;
  update_note: string;
  available_version?: string | null;
  release_url?: string | null;
}

export type CompatStatus = "ok" | "warn" | "error";

export interface CompatCheckItem {
  id: string;
  title: string;
  status: CompatStatus;
  summary: string;
  is_drift: boolean;
}

export interface CompatReport {
  halcyon_version: string;
  codex_version: string;
  checked_at: string;
  overall: CompatStatus;
  drift_count: number;
  items: CompatCheckItem[];
  redacted_summary: string;
}

export interface BalanceRow {
  label: string;
  pct: number | null;
  reset: string | null;
  reset_at_ms: number | null;
  window_secs?: number | null;
  detail: string | null;
  text: string;
}

export interface RouteKeyBalance {
  keyId: string;
  label: string;
  enabled: boolean;
  priority: number;
  configured: boolean;
  masked: string | null;
  rows: BalanceRow[] | null;
  status: string | null;
  fetchedAtMs?: number | null;
  cooldownUntilMs?: number | null;
}

/** 是否按 Key 池结构展示（非「仅 default 单槽」的显式 keys，含非 default 单 Key 与空池）。 */
export function hasMultiKeyPool(b: Pick<RouteBalance, "keys">): boolean {
  return Array.isArray(b.keys) && !(b.keys.length === 1 && b.keys[0].keyId === "default");
}

export interface RouteBalance {
  name: string;
  display_name?: string;
  preset?: Preset;
  kind?: "plan" | "balance";
  has_key?: boolean;
  status: string | null;
  raw: string | null;
  fetched_at_ms?: number | null;
  rows: BalanceRow[] | null;
  keys?: RouteKeyBalance[];
}

// ---------- 任务中心 ----------

export interface TaskFilter {
  includeArchived?: boolean;
  includeGuardianReview?: boolean;
  query?: string | null;
  provider?: string | null;
  status?: string | null;
}

export interface TaskSummary {
  threadId: string;
  title: string | null;
  project: string | null;
  projectSource?: ProjectSource | null;
  parentThreadId?: string | null;
  cwd: string | null;
  cwdExists: boolean | null;
  modelProvider: string | null;
  model: string | null;
  /** 最近使用 Key 的备注名；无使用或无法可靠归因时为 null/undefined，UI 仅展示 label。 */
  recentKeyLabel?: string | null;
  reasoningEffort: string | null;
  source: "normal" | "subagent" | "guardian_review" | string;
  archived: boolean;
  createdAt: number | null;
  updatedAt: number | null;
  rolloutPath: string | null;
  shardFormat: ".jsonl" | ".jsonl.zst" | "missing" | string;
  shardCount: number;
  totalBytes: number;
  hasComplexCheckpoint: boolean;
  providerMismatch: string | null;
  providerIssueKind?: "missing" | "unavailable" | null;
  modelMismatch: string | null;
  canMigrate: boolean;
  migrateBlockReason: string | null;
  staleRootsCount: number;
  lineageBreaksCount: number;
  oversizedImages: number;
  isParentOfOthers: boolean;
}

export interface ShardFileInfo {
  name: string;
  format: string;
  bytes: number;
  inArchivedDir: boolean;
}

export interface TaskDetail {
  summary: TaskSummary;
  shardFiles: ShardFileInfo[];
  staleRoots: string[];
  lineageBreaks: string[];
  replayError: string | null;
}

export interface MigrationModelOption {
  id: string;
  displayName: string;
  group: string | null;
  realModel: string;
}

export interface MigrationTargetOptions {
  targetProvider: string;
  defaultModel: string | null;
  candidateModels: string[];
  candidateModelOptions?: MigrationModelOption[];
  missingKeyWarning: string | null;
  sourceNote: string;
}

export interface RegisteredProvider {
  id: string;
  name: string;
  isActive: boolean;
}

export interface ProviderChangeSkip {
  threadId: string;
  title?: string | null;
  reason: string;
}

export interface ProviderChangeReport {
  enqueued: number;
  skipped: ProviderChangeSkip[];
}

export interface BatchRepairEntry {
  threadId: string;
  title: string | null;
  project: string | null;
  outcome: "done" | "failed" | "skipped";
  details: string[];
  /** 批次实际执行的修复门类（由后端 BatchRepairEntry 直接下发；旧事件可能缺省）。 */
  kinds?: AutoQueueItem["kinds"];
  phase?: "execute" | "enqueue";
}

export interface BatchRepairSummary {
  done: number;
  failed: number;
  skipped: number;
  remaining: number;
  elapsedMs: number;
  paused: boolean;
  items: BatchRepairEntry[];
  title?: string;
}

export interface BatchItemOutcome {
  threadId: string;
  status: "done" | "failed" | "aborted";
  error: string | null;
  backupPath: string | null;
}

// ---------- 任务修复队列 ----------

export interface AutoQueueItem {
  threadId: string;
  title: string | null;
  project: string | null;
  requiresValidation?: boolean;
  targetCwd?: string | null;
  migrationFrom?: string | null;
  targetProvider?: string | null;
  targetModel?: string | null;
  kinds?: { model?: boolean; roots?: boolean; lineage?: boolean; images?: boolean; migration?: boolean; cwd?: boolean };
  status: "pending" | "done" | { failed: string };
}

export interface AutoQueue {
  targetModel: string;
  targetProvider?: string | null;
  items: AutoQueueItem[];
}

export interface AutoQueueState {
  recovery_required?: boolean;
  queue: AutoQueue | null;
  codex_running: boolean;
  executing: boolean;
}

export interface AutoRepairResult {
  done: number;
  failed: number;
  skipped: number;
}

export interface RepairProgress {
  settled: number;
  total: number;
  threadId: string;
  ok: boolean;
  skipped?: boolean;
  elapsedMs?: number;
}

// ---------- 修复页统一扫描 ----------

export interface StaleRoot {
  path: string;
  action: "Remove" | { Remap: string[] };
}

export interface LineageBreak {
  shard: string;
  parentRef: string;
  reason: string;
}

export interface UnifiedTask {
  threadId: string;
  title?: string;
  project?: string;
  projectSource?: ProjectSource | null;
  parentThreadId?: string | null;
  cwdExists?: boolean | null;
  modelMismatch?: string;
  providerMismatch?: string;
  providerIssueKind?: "missing" | "unavailable" | null;
  canMigrate?: boolean;
  archived?: boolean;
  staleRoots: StaleRoot[];
  lineageBreaks: LineageBreak[];
  oversizedImages: number;
  /** UI 批次后本地标记：图片瘦身已成功执行，展示计数回退当前 inventory（下次深扫新对象自然清除）。 */
  oversizedImagesFromInventory?: boolean;
}

export interface UnifiedScanReport {
  default_model: string;
  default_provider: string;
  tasks: UnifiedTask[];
}

export interface MigrationPreview {
  currentProvider: string | null;
  targetProvider: string;
  currentModel: string | null;
  targetModel: string;
  providerConflict: boolean;
  cwdMissing: boolean | null;
  staleRoots: number;
  replay: {
    messages: number;
    reasoningContent: number;
    encryptedReasoning: number;
    incompleteTools: number;
    completeToolPairs: number;
    shards: number;
  } | null;
  replayError: string | null;
  migrationError?: string | null;
}

export type PreviewState = MigrationPreview | "loading" | "error" | null;

export function hasIndependentRepair(t: UnifiedTask) {
  return t.staleRoots.length > 0 || t.lineageBreaks.length > 0;
}

export function selectableTaskIds(tasks: UnifiedTask[], state: AutoQueueState | null) {
  const blocked = new Set(
    (state?.queue?.items ?? [])
      .filter((i) => i.status === "pending" || i.status === "done")
      .map((i) => i.threadId),
  );
  const ids = new Set<string>();
  for (const t of tasks) {
    if (blocked.has(t.threadId) || t.archived === true) continue;
    if (hasIndependentRepair(t) || (t.providerMismatch == null && t.modelMismatch != null)) {
      ids.add(t.threadId);
    }
  }
  return ids;
}

export interface RuntimeInfo {
  mode: "portable" | "installed";
  data_dir: string;
  config_path: string;
}

export interface RepairRecord {
  threadId: string;
  title?: string | null;
  project?: string | null;
  projectSource?: ProjectSource | null;
  targetCwd?: string | null;
  kinds: { model: boolean; roots: boolean; lineage?: boolean; images?: boolean; migration?: boolean; cwd?: boolean };
  outcome: string;
  details: string[];
  executedAt: string;
  elapsedMs?: number;
}

export type CleanupPolicy =
  | { mode: "keepLatestPerFile"; keep: number }
  | { mode: "olderThanDays"; days: number };

export interface BackupEntry {
  path: string;
  originalKey: string;
  kind: "migration" | "slim" | "lineage" | "globalState" | "projection" | "deletedTask";
  bytes: number;
  modifiedMs: number;
}

export interface CleanupPreview {
  totalCount: number;
  totalBytes: number;
  matchCount: number;
  matchBytes: number;
  entries: BackupEntry[];
}

export interface CleanupResult {
  deletedCount: number;
  freedBytes: number;
  failed: string[];
}

export type Page = "usage" | "repair" | "log";
export type SettingsTab = "general" | "entries" | "compat" | "about";

export const SETTINGS_NAV: Array<[SettingsTab, string]> = [
  ["general", "全局与接入"],
  ["entries", "上游入口"],
  ["compat", "兼容自检"],
  ["about", "关于与更新"],
];

// ---------- 上游入口编辑态 ----------

export interface EntryRow {
  /** 新建行允许编辑 key；已有行锁定 key 以免旧会话串 Key。 */
  key: string;
  isNew: boolean;
  display_name: string;
  enabled: boolean;
  preset: Preset | "";
  upstream: string;
  models: EntryModel[];
  web_search: string;
  web_search_note_max: string;
  multi_image_tool_mode: ImageMultiToolMode | "";
  image_slim_threshold_mb: string;
  image_slim_keep_recent: string;
  strip_encrypted_reasoning: boolean;
  balance: BalanceCfg | null;
  keys?: EntryKeyMeta[];
}

export function balanceSummary(b: BalanceCfg | null): string {
  if (!b) return "自动识别";
  if (b.template === "none") return "已关闭";
  if (b.template === "custom") return "自定义规则";
  if (b.template) return `内置模板 ${b.template}`;
  return b.url ? "自动识别（改 URL）" : "自动识别";
}

export const emptyConfig: ShimConfig = {
  listen: "127.0.0.1:8788",
  log_level: "info",
  log_file: "",
  entries: {},
  entry_order: [],
  retired_entry_keys: [],
  orphan_header: true,
  image_slim_threshold_mb: 15,
  image_slim_keep_recent: 5,
};

function parseOptionalInt(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const n = Number(trimmed);
  return Number.isFinite(n) && n >= 0 ? Math.floor(n) : null;
}

export function normalizeEntryOrder(order: string[] | undefined, keys: string[]): string[] {
  const keySet = new Set(keys);
  const seen = new Set<string>();
  const out: string[] = [];
  for (const raw of order ?? []) {
    const key = raw.trim();
    if (key && keySet.has(key) && !seen.has(key)) {
      seen.add(key);
      out.push(key);
    }
  }
  const rest = [...keys].sort((a, b) => a.localeCompare(b));
  for (const key of rest) {
    if (!seen.has(key)) {
      seen.add(key);
      out.push(key);
    }
  }
  return out;
}

export function toEntryRows(config: ShimConfig): EntryRow[] {
  const entries = config.entries ?? {};
  const orderedKeys = normalizeEntryOrder(config.entry_order, Object.keys(entries));
  const rows: EntryRow[] = [];
  for (const key of orderedKeys) {
    const e = entries[key];
    rows.push({
      key,
      isNew: false,
      display_name: e.display_name ?? key,
      enabled: e.enabled ?? true,
      preset: e.preset ?? "",
      upstream: e.upstream ?? "",
      models: (e.models ?? []).map((m) => ({ ...m })),
      web_search: e.compat?.web_search ?? "note",
      web_search_note_max: e.compat?.web_search_note_max != null ? String(e.compat.web_search_note_max) : "",
      multi_image_tool_mode: e.compat?.multi_image_tool_mode ?? "",
      image_slim_threshold_mb:
        e.compat?.image_slim_threshold_mb != null ? String(e.compat.image_slim_threshold_mb) : "",
      image_slim_keep_recent:
        e.compat?.image_slim_keep_recent != null ? String(e.compat.image_slim_keep_recent) : "",
      strip_encrypted_reasoning: Boolean(e.compat?.strip_encrypted_reasoning),
      balance: e.balance ?? null,
      keys: e.keys ? normalizeKeyMetaList(e.keys) : undefined,
    });
  }
  return rows;
}

/** 转换编辑态为持久化配置（保留 `entry_order`、`web_search_note_max`、全局图片阈值与 `retired_entry_keys`，绝不含 API Key）。 */
export function toConfig(rows: EntryRow[], base: ShimConfig): ShimConfig {
  const entries: Record<string, UpstreamEntry> = {};
  const entry_order: string[] = [];
  const seen = new Set<string>();
  for (const row of rows) {
    const key = row.key.trim();
    if (!key) continue;
    if (!seen.has(key)) {
      seen.add(key);
      entry_order.push(key);
    }
    const compat: CompatOverrides = {
      web_search: row.web_search,
    };
    const noteMax = parseOptionalInt(row.web_search_note_max);
    if (noteMax !== null) compat.web_search_note_max = noteMax;
    if (row.multi_image_tool_mode) compat.multi_image_tool_mode = row.multi_image_tool_mode;
    const slimMb = parseOptionalInt(row.image_slim_threshold_mb);
    if (slimMb !== null) compat.image_slim_threshold_mb = slimMb;
    const slimKeep = parseOptionalInt(row.image_slim_keep_recent);
    if (slimKeep !== null) compat.image_slim_keep_recent = slimKeep;
    if (row.strip_encrypted_reasoning) compat.strip_encrypted_reasoning = true;

    entries[key] = {
      display_name: row.display_name.trim() || key,
      enabled: row.enabled,
      preset: row.preset || null,
      upstream: row.upstream.trim(),
      models: row.models
        .map((m) => ({
          ...m,
          id: m.id.trim(),
          display_name: m.display_name?.trim() || null,
          context_window:
            m.context_window != null && Number.isFinite(m.context_window) && m.context_window > 0
              ? Math.floor(m.context_window)
              : null,
          ...normalizeModelReasoning(m.supported_reasoning_levels, m.default_reasoning_level),
        }))
        .filter((m) => m.id.length > 0),
      compat,
      balance: row.balance,
      // 仅传 Key 元数据四字段，绝不携带 apiKey / 明文；无 keys 元数据时省略以保持旧配置兼容。
      ...(row.keys
        ? { keys: normalizeKeyMetaList(row.keys) }
        : {}),
    };
  }
  return {
    ...base,
    entries,
    entry_order,
    retired_entry_keys: Array.from(new Set(base.retired_entry_keys ?? [])).sort(),
  };
}

// ---------- 导入导出（严格排除 API Key） ----------

interface EntriesExport {
  kind: "halcyon-routes";
  version: 2;
  exportedAt: string;
  entries: Record<string, UpstreamEntry>;
  entry_order?: string[];
}

export function exportRoutesPayload(rows: EntryRow[]): string {
  const config = toConfig(rows, emptyConfig);
  const payload: EntriesExport = {
    kind: "halcyon-routes",
    version: 2,
    exportedAt: new Date().toISOString(),
    entries: config.entries ?? {},
    entry_order: config.entry_order ?? [],
  };
  return JSON.stringify(payload, null, 2);
}

/** 解析导入文件（仅接受 v2 `entries` 格式），强制剥离任何意外出现的 `api_key` 字段。 */
export function parseRoutesImport(text: string): Record<string, UpstreamEntry> {
  let data: unknown;
  try {
    data = JSON.parse(text);
  } catch {
    throw new Error("文件不是合法 JSON");
  }
  const obj = data as { kind?: string; entries?: unknown };
  if (obj.kind !== "halcyon-routes") {
    throw new Error('文件格式不对：需要 Codex Switch 导出的入口文件（kind="halcyon-routes"）');
  }
  if (!obj.entries || typeof obj.entries !== "object") {
    throw new Error("导入文件缺少 entries 字段");
  }
  const out: Record<string, UpstreamEntry> = {};
  for (const [key, raw] of Object.entries(obj.entries as Record<string, UpstreamEntry>)) {
    if (!key.trim()) throw new Error("存在空 key 的入口");
    if (typeof raw.upstream !== "string" || !/^https?:\/\//.test(raw.upstream.trim())) {
      throw new Error(`入口 ${key} 的上游地址必须以 http(s):// 开头`);
    }
    out[key] = {
      display_name: raw.display_name || key,
      enabled: raw.enabled ?? true,
      preset: raw.preset ?? null,
      upstream: raw.upstream.trim(),
      models: Array.isArray(raw.models) ? raw.models : [],
      keys: Array.isArray(raw.keys)
        ? normalizeKeyMetaList(raw.keys as EntryKeyMeta[]).map((k) => ({ ...k }))
        : undefined,
      compat: raw.compat ?? {},
      balance: raw.balance ?? null,
    };
  }
  return out;
}

// ---------- 子代理副本验收报告 ----------

export type SubagentValidationStepId =
  | "snapshot"
  | "preflight"
  | "migrate"
  | "resume"
  | "turn"
  | "original";

export interface SubagentValidationStep {
  id: SubagentValidationStepId;
  label: string;
  status: "passed" | "failed" | "skipped";
  detail: string | null;
}

export interface SubagentValidationReport {
  threadId: string;
  targetProvider: string;
  targetModel: string;
  status: "passed" | "failed";
  canApprove: boolean;
  originalUnchanged: boolean;
  startedAt: string;
  finishedAt: string;
  steps: SubagentValidationStep[];
}

/** 严格放行条件：四项标志全过且 threadId / targetProvider / targetModel 与队列项完全一致。 */
export function canApproveValidationReport(
  target: { threadId: string; targetProvider?: string | null; targetModel?: string | null },
  report: SubagentValidationReport | null | undefined,
): boolean {
  return Boolean(
    report &&
      report.status === "passed" &&
      report.canApprove &&
      report.originalUnchanged &&
      report.threadId === target.threadId &&
      report.targetProvider === (target.targetProvider ?? null) &&
      report.targetModel === (target.targetModel ?? null),
  );
}

// ---------- 离线图片预览与逐图瘦身选择 ----------

export type ImageSlimAction = "slim" | "keep";

export interface ThreadImageItem {
  imageId: string;
  shardRef: string;
  timestamp: string | null;
  mime: string;
  byteSize: number;
  width?: number | null;
  height?: number | null;
  thumbnailDataUrl: string;
  defaultAction: ImageSlimAction;
  writable: boolean;
}

export interface ThreadImagePage {
  threadId: string;
  items: ThreadImageItem[];
  nextCursor: string | null;
  sourceFingerprint: string;
  writable: boolean;
}

export interface ImageSlimOverride {
  imageId: string;
  action: ImageSlimAction;
}

export interface ImageSlimSelectionResult {
  enqueued?: number;
  skipped?: { threadId?: string; imageId?: string; reason?: string }[];
}
