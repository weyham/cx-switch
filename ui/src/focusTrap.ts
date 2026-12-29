import { useEffect, useRef } from "react";
import { isUsableFocusTarget, type FocusTargetLike } from "./focusRestore";

export const FOCUSABLE_SELECTOR =
  'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), summary, [tabindex]';

export interface FocusableLike extends FocusTargetLike {
  getClientRects?: () => ArrayLike<unknown>;
  getBoundingClientRect?: () => { top: number; bottom: number };
  closest?: (selector: string) => unknown;
  getAttribute?: (name: string) => string | null;
  checkVisibility?: () => boolean;
}

export interface TrapContainerLike {
  querySelectorAll: (selector: string) => ArrayLike<FocusableLike>;
  focus?: (options?: { preventScroll?: boolean }) => void;
  getBoundingClientRect?: () => { top: number; bottom: number };
  scrollTop?: number;
}

export interface TrapKeyEventLike {
  key: string;
  shiftKey?: boolean;
  target?: unknown;
  defaultPrevented?: boolean;
  preventDefault: () => void;
  stopPropagation?: () => void;
}

function parentOf(node: unknown): unknown {
  return node && typeof node === "object" ? (node as { parentElement?: unknown }).parentElement : undefined;
}

function isTrappableElement(el: FocusableLike | null | undefined): el is FocusableLike {
  if (!el || typeof el.focus !== "function") return false;
  if (el.disabled === true) return false;
  if (typeof el.getAttribute === "function" && el.getAttribute("tabindex") === "-1") return false;
  if (typeof el.getClientRects === "function" && el.getClientRects().length === 0) return false;
  // 闭合 details 折叠正文控件在 Chrome 下仍可能有 clientRects 但无法 focus；summary 本身保留可聚焦。
  if (typeof el.checkVisibility === "function" && !el.checkVisibility()) return false;
  if (typeof el.closest === "function") {
    if (el.closest("[inert]")) return false;
    const closedDetails = el.closest("details:not([open])");
    if (closedDetails && parentOf(el.closest("summary")) !== closedDetails) return false;
  }
  return true;
}

/** 收集弹窗内当前可见、非 inert、可 Tab 聚焦的控件（保留 details 的 summary，排除闭合 details 正文与 tabindex=-1 容器）。 */
export function getFocusableElements(container: TrapContainerLike | null | undefined): FocusableLike[] {
  if (!container || typeof container.querySelectorAll !== "function") return [];
  const list = container.querySelectorAll(FOCUSABLE_SELECTOR);
  const items: FocusableLike[] = [];
  for (let i = 0; i < list.length; i++) {
    const el = list[i];
    if (isTrappableElement(el)) items.push(el);
  }
  return items;
}

/** 计算把弹窗内目标滚动进可视区域所需的容器 scrollTop（只作用于弹窗自身滚动容器，不滚动主页面）。 */
export function nextModalScrollTop(
  containerRect: { top: number; bottom: number },
  targetRect: { top: number; bottom: number },
  currentScrollTop: number,
  margin = 8,
): number {
  const minTop = containerRect.top + margin;
  const maxBottom = containerRect.bottom - margin;
  if (targetRect.top < minTop) return Math.max(0, currentScrollTop + (targetRect.top - minTop));
  if (targetRect.bottom > maxBottom) return Math.max(0, currentScrollTop + (targetRect.bottom - maxBottom));
  return currentScrollTop;
}

/** 弹窗内部移动焦点：preventScroll 防止带动外部页面滚动，再仅调整弹窗自身 scrollTop 保证目标可见。 */
export function focusInModal(container: TrapContainerLike, target: FocusableLike): void {
  target.focus({ preventScroll: true });
  if (typeof container.getBoundingClientRect !== "function" || typeof target.getBoundingClientRect !== "function") return;
  if (typeof container.scrollTop !== "number") return;
  const nextScrollTop = nextModalScrollTop(container.getBoundingClientRect(), target.getBoundingClientRect(), container.scrollTop);
  if (nextScrollTop !== container.scrollTop) {
    (container as { scrollTop: number }).scrollTop = nextScrollTop;
  }
}

/** 计算 Tab / Shift+Tab 的下一目标索引：首尾双向循环，焦点不在列表内时 Tab 进首位、Shift+Tab 回末位。 */
export function nextTrapFocusIndex(currentIndex: number, count: number, shiftKey: boolean): number {
  if (count <= 0) return -1;
  if (currentIndex < 0 || currentIndex >= count) return shiftKey ? count - 1 : 0;
  if (shiftKey) return currentIndex === 0 ? count - 1 : currentIndex - 1;
  return currentIndex === count - 1 ? 0 : currentIndex + 1;
}

/**
 * 弹窗键盘守卫：Tab 只在容器内循环；Escape 只关闭当前子弹窗并阻断冒泡（不连带退出设置）；其余按键不拦截。
 */
export function handleModalTrapKeyDown(
  event: TrapKeyEventLike,
  container: TrapContainerLike | null | undefined,
  onEscape: () => void,
  activeElement?: unknown,
): boolean {
  if (event.defaultPrevented) return false;
  if (event.key === "Escape") {
    event.preventDefault();
    event.stopPropagation?.();
    onEscape();
    return true;
  }
  if (event.key !== "Tab" || !container) return false;
  event.preventDefault();
  const items = getFocusableElements(container);
  if (items.length === 0) {
    container.focus?.({ preventScroll: true });
    return true;
  }
  const active = activeElement !== undefined ? activeElement : event.target;
  const currentIndex = items.indexOf(active as FocusableLike);
  const nextIndex = nextTrapFocusIndex(currentIndex, items.length, Boolean(event.shiftKey));
  const nextTarget = items[nextIndex];
  if (nextTarget) focusInModal(container, nextTarget);
  return true;
}

// 已挂载弹窗注册表：App 据此在子弹窗打开期间忽略外部切分类（含托盘 navigate-about），避免弹窗被藏进 inert pane。
const activeModalTokens = new Set<object>();

export function activeModalTrapCount(): number {
  return activeModalTokens.size;
}

export function hasActiveModalTrap(): boolean {
  return activeModalTrapCount() > 0;
}

/** 弹窗关闭时优先恢复打开前控件；若其已失效、为 BODY 或 disabled，则回退到指定可用目标（绝不硬 focus disabled）。 */
export function resolveModalRestoreTarget(
  previous: FocusTargetLike | null | undefined,
  fallback: FocusTargetLike | null | undefined,
  body?: unknown,
): FocusTargetLike | null {
  if (isUsableFocusTarget(previous, body)) return previous;
  if (isUsableFocusTarget(fallback, body)) return fallback;
  return null;
}

/**
 * 子弹窗焦点圈定：打开时聚焦内部首个可用控件；Tab/Shift+Tab 双向不越界；Esc 仅关弹窗；卸载后焦点复位到打开前控件。
 */
export function useModalFocusTrap<T extends HTMLElement = HTMLDivElement>(
  onClose: () => void,
  fallbackFocus?: () => FocusTargetLike | null,
) {
  const containerRef = useRef<T | null>(null);
  const onCloseRef = useRef(onClose);
  const fallbackFocusRef = useRef(fallbackFocus);

  useEffect(() => {
    onCloseRef.current = onClose;
    fallbackFocusRef.current = fallbackFocus;
  });

  useEffect(() => {
    const token = {};
    activeModalTokens.add(token);
    const container = containerRef.current;
    if (!container || typeof document === "undefined") {
      return () => {
        activeModalTokens.delete(token);
      };
    }

    const previous = document.activeElement as FocusTargetLike | null;
    const initialItems = getFocusableElements(container);
    const initialTarget = initialItems[0] ?? (container as unknown as FocusableLike);
    focusInModal(container, initialTarget);

    const onKeyDown = (event: KeyboardEvent) => {
      handleModalTrapKeyDown(event, container, () => onCloseRef.current(), document.activeElement);
    };
    container.addEventListener("keydown", onKeyDown);

    return () => {
      activeModalTokens.delete(token);
      container.removeEventListener("keydown", onKeyDown);
      const active = document.activeElement;
      const focusStillLocal = !active || active === document.body || container.contains(active);
      if (focusStillLocal) {
        const target = resolveModalRestoreTarget(previous, fallbackFocusRef.current?.() ?? null, document.body);
        target?.focus({ preventScroll: true });
      }
    };
  }, []);

  return containerRef;
}
