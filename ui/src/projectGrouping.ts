import type { ProjectSource, RepairRecord, TaskSummary } from "./types";

export const UNASSIGNED_PROJECT = "未归属项目";

export function nonEmptyProject(project?: string | null): string | null {
  const trimmed = project?.trim();
  return trimmed ? trimmed : null;
}

export function timestampToMs(value: number | null | undefined): number {
  if (value == null || !Number.isFinite(value) || value <= 0) return 0;
  return value < 1e11 ? value * 1000 : value;
}

function parseLocalTime(value?: string): number {
  if (!value) return 0;
  const ms = Date.parse(value.trim().replace(" ", "T"));
  return Number.isNaN(ms) ? 0 : ms;
}

export interface ProjectBucket<T> {
  name: string;
  rows: T[];
  latestActivity: number;
}

/** 按项目分组：项目按最近活动降序，未归属项目固定置底；不使用 cwd 推断归属。 */
export function groupByProject<T>(
  rows: T[],
  getProject: (row: T) => string | null | undefined,
  getActivity: (row: T) => number,
): ProjectBucket<T>[] {
  const buckets = new Map<string, ProjectBucket<T>>();
  for (const row of rows) {
    const name = nonEmptyProject(getProject(row)) ?? UNASSIGNED_PROJECT;
    let bucket = buckets.get(name);
    if (!bucket) {
      bucket = { name, rows: [], latestActivity: 0 };
      buckets.set(name, bucket);
    }
    bucket.rows.push(row);
    bucket.latestActivity = Math.max(bucket.latestActivity, getActivity(row));
  }
  for (const bucket of buckets.values()) {
    bucket.rows = [...bucket.rows].sort((a, b) => getActivity(b) - getActivity(a));
  }
  return [...buckets.values()].sort((a, b) => {
    if (a.name === UNASSIGNED_PROJECT) return b.name === UNASSIGNED_PROJECT ? 0 : 1;
    if (b.name === UNASSIGNED_PROJECT) return -1;
    return b.latestActivity - a.latestActivity || a.name.localeCompare(b.name, "zh-CN");
  });
}

export interface HistoryAttribution {
  record: RepairRecord;
  originalIndex: number;
  project: string | null;
  projectSource: ProjectSource | null;
  activity: number;
}

/** 历史记录按当前任务的有效项目归属展示，不修改历史记录本身；删除仍用原始下标。 */
export function resolveHistoryAttribution(
  records: RepairRecord[] | null,
  currentTasks: TaskSummary[] | null,
): HistoryAttribution[] {
  const byId = currentTasks ? new Map(currentTasks.map((task) => [task.threadId, task])) : null;
  return (records ?? []).map((record, originalIndex) => {
    const current = byId?.get(record.threadId);
    const project = current ? nonEmptyProject(current.project) : nonEmptyProject(record.project);
    const projectSource = current
      ? (current.projectSource ?? null)
      : nonEmptyProject(record.project)
        ? (record.projectSource ?? null)
        : null;
    return {
      record,
      originalIndex,
      project,
      projectSource,
      activity: parseLocalTime(record.executedAt),
    };
  });
}
