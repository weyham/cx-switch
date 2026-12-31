/** 创建底部哨兵 IntersectionObserver（接近视口 200px 内即预取）；无 IO 或元素时返回 null 走按钮兜底。 */
export function createLogSentinelObserver(el: Element | null, onLoadMore?: () => void): (() => void) | null {
  if (!el || !onLoadMore || typeof IntersectionObserver !== "function") return null;
  const observer = new IntersectionObserver(
    (entries) => {
      if (entries.some((entry) => entry.isIntersecting)) onLoadMore();
    },
    { root: null, rootMargin: "200px 0px 200px 0px", threshold: 0 },
  );
  observer.observe(el);
  return () => observer.disconnect();
}
