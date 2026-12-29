export interface FocusTargetLike {
  focus: (options?: { preventScroll?: boolean }) => void;
  isConnected?: boolean;
  disabled?: boolean;
}

/** 判断目标是否仍在文档中且可实际获得焦点（排除已卸载节点、BODY 占位与 disabled 控件）。 */
export function isUsableFocusTarget(el: FocusTargetLike | null | undefined, body?: unknown): el is FocusTargetLike {
  if (!el || typeof el.focus !== "function") return false;
  if (el.disabled === true) return false;
  if (body != null && el === body) return false;
  if (typeof el.isConnected === "boolean" && !el.isConnected) return false;
  return true;
}

export function resolveReturnFocusTarget(
  preferred: FocusTargetLike | null | undefined,
  fallback: FocusTargetLike | null | undefined,
  body?: unknown,
): FocusTargetLike | null {
  if (isUsableFocusTarget(preferred, body)) return preferred;
  if (isUsableFocusTarget(fallback, body)) return fallback;
  return null;
}

/** 优先恢复原目标，若已 detached/失效则回退到主侧栏设置按钮，统一 preventScroll 避免跳动滚动位置。 */
export function restoreReturnFocus(
  preferred: FocusTargetLike | null | undefined,
  fallback: FocusTargetLike | null | undefined,
  body?: unknown,
): boolean {
  const target = resolveReturnFocusTarget(preferred, fallback, body);
  if (!target) return false;
  try {
    target.focus({ preventScroll: true });
    return true;
  } catch {
    try {
      target.focus();
      return true;
    } catch {
      return false;
    }
  }
}
