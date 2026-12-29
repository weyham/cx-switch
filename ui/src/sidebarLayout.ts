export const SIDEBAR_DEFAULT_WIDTH = 400;
export const SIDEBAR_MIN_WIDTH = 240;
export const SIDEBAR_MAX_WIDTH = 480;
export const SIDEBAR_MAX_VW_RATIO = 0.45;
export const SIDEBAR_KEY_STEP = 16;
export const SIDEBAR_STORAGE_KEY = "halcyon.sidebarWidth";

export interface SidebarLayoutMetrics {
  width: number;
  min: number;
  max: number;
}

function normalizedViewport(viewportWidth: number): number {
  return Number.isFinite(viewportWidth) && viewportWidth > 0 ? viewportWidth : 1200;
}

/** 45vw 视口宽度上限（向下取整保证不超过 45vw）。 */
export function sidebarCap(viewportWidth: number): number {
  return Math.floor(normalizedViewport(viewportWidth) * SIDEBAR_MAX_VW_RATIO);
}

/** 当前视口下实际可达范围：手动与显示均受 min(480, floor(45vw)) 约束；vw<534 时上限优先于 240 下限。 */
export function sidebarBounds(viewportWidth: number): { min: number; max: number } {
  const max = Math.min(SIDEBAR_MAX_WIDTH, sidebarCap(viewportWidth));
  const min = Math.min(SIDEBAR_MIN_WIDTH, max);
  return { min, max };
}

/**
 * 按用户偏好与当前视口计算实际宽度与 ARIA min/max。
 * preferred 为用户期望偏好（不被视口被动覆盖），width 始终满足 min <= width <= max 且不超过 45vw。
 */
export function resolveSidebarWidth(preferred: number | null, viewportWidth: number): SidebarLayoutMetrics {
  const { min, max } = sidebarBounds(viewportWidth);
  const base = preferred == null || !Number.isFinite(preferred) ? SIDEBAR_DEFAULT_WIDTH : preferred;
  const width = Math.min(max, Math.max(min, Math.round(base)));
  return { width, min, max };
}

/** 手动拖拽/键盘调整的显式目标宽度钳制（钳到当下可达 [min, max]）。 */
export function clampExplicitWidth(raw: number, viewportWidth: number): number {
  const { min, max } = sidebarBounds(viewportWidth);
  if (!Number.isFinite(raw)) return min;
  return Math.min(max, Math.max(min, Math.round(raw)));
}

/** 解析 localStorage 偏好值：仅接受有限数值并规范到硬范围 [240, 480]，其余返回 null 表示无自定义偏好。 */
export function parseStoredSidebarWidth(raw: string | null): number | null {
  if (raw == null || raw.trim() === "") return null;
  const value = Number(raw);
  if (!Number.isFinite(value)) return null;
  return Math.min(SIDEBAR_MAX_WIDTH, Math.max(SIDEBAR_MIN_WIDTH, Math.round(value)));
}
