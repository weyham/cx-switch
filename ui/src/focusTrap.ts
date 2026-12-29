import { useEffect, useRef } from "react";
import { isUsableFocusTarget, type FocusTargetLike } from "./focusRestore";

export const FOCUSABLE_SELECTOR =
  'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]';

export interface FocusableLike extends FocusTargetLike {
  getClientRects?: () => ArrayLike<unknown>;
  closest?: (selector: string) => unknown;
  getAttribute?: (name: string) => string | null;
  checkVisibility?: () => boolean;
}

export interface TrapContainerLike {
  querySelectorAll: (selector: string) => ArrayLike<FocusableLike>;
  focus?: (options?: { preventScroll?: boolean }) => void;
}

export interface TrapKeyEventLike {
  key: string;
  shiftKey?: boolean;
  target?: unknown;
  defaultPrevented?: boolean;
  preventDefault: () => void;
  stopPropagation?: () => void;
}

function isTrappableElement(el: FocusableLike | null | undefined): el is FocusableLike {
  if (!el || typeof el.focus !== "function") return false;
  if (el.disabled === true) return false;
  if (typeof el.getAttribute === "function" && el.getAttribute("tabindex") === "-1") return false;
  if (typeof el.getClientRects === "function" && el.getClientRects().length === 0) return false;
  // 闭合 details 内部控件在 Chrome 下仍可能有 clientRects 但无法 focus，须用 checkVisibility/details 排除。
  if (typeof el.checkVisibility === "function" && !el.checkVisibility()) return false;
  if (typeof el.closest === "function" && (el.closest("[inert]") || el.closest("details:not([open])"))) return false;
  return true;
}

/** 收集弹窗内当前可见、非 inert、可 Tab 聚焦的控件（排除关闭的 details 内容与 tabindex=-1 容器）。 */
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
  items[nextIndex]?.focus({ preventScroll: true });
  return true;
}

// 已挂载弹窗注册表：App 据此在子弹窗打开期间忽略外部切分类（含托盘 navigate-about），避免弹窗被藏进 inert pane。
const activeModalTokens = new Set<object>();

export function hasActiveModalTrap(): boolean {
  return activeModalTokens.size > 0;
}

/**
 * 子弹窗焦点圈定：打开时聚焦内部首个可用控件；Tab/Shift+Tab 双向不越界；Esc 仅关弹窗；卸载后焦点复位到打开前控件。
 */
export function useModalFocusTrap<T extends HTMLElement = HTMLDivElement>(onClose: () => void) {
  const containerRef = useRef<T | null>(null);
  const onCloseRef = useRef(onClose);

  useEffect(() => {
    onCloseRef.current = onClose;
  }, [onClose]);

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
    const initialTarget = (initialItems[0] ?? container) as unknown as FocusTargetLike;
    initialTarget.focus({ preventScroll: true });

    const onKeyDown = (event: KeyboardEvent) => {
      handleModalTrapKeyDown(event, container, () => onCloseRef.current(), document.activeElement);
    };
    container.addEventListener("keydown", onKeyDown);

    return () => {
      activeModalTokens.delete(token);
      container.removeEventListener("keydown", onKeyDown);
      const active = document.activeElement;
      const focusStillLocal = !active || active === document.body || container.contains(active);
      if (focusStillLocal && isUsableFocusTarget(previous, document.body)) {
        previous.focus({ preventScroll: true });
      }
    };
  }, []);

  return containerRef;
}
