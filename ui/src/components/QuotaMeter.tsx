import type { BalanceRow, UsageDisplay } from "../types";

/** 紧凑倒计时：`2h18m` / `3d4h` / `18d` / `40m`。过期或缺失返回 null。 */
export function formatCountdown(resetAtMs: number | null | undefined, nowMs: number): string | null {
  if (resetAtMs == null) return null;
  const remain = resetAtMs - nowMs;
  if (remain <= 0) return "已到期";
  const totalMinutes = Math.max(1, Math.floor(remain / 60_000));
  const days = Math.floor(totalMinutes / 1440);
  const hours = Math.floor((totalMinutes % 1440) / 60);
  const minutes = totalMinutes % 60;
  if (days >= 7) return `${days}d`;
  if (days > 0) return hours > 0 ? `${days}d${hours}h` : `${days}d`;
  if (hours > 0) return minutes > 0 ? `${hours}h${minutes}m` : `${hours}h`;
  return `${minutes}m`;
}

/** 相对更新时间：`刚刚` / `1 分钟前` / `2 小时前` / `1 天前`。 */
export function formatFetchedAge(nowMs: number, fetchedAtMs: number | null | undefined): string | null {
  if (fetchedAtMs == null) return null;
  const minutes = Math.max(0, Math.floor((nowMs - fetchedAtMs) / 60_000));
  if (minutes === 0) return "刚刚";
  if (minutes < 60) return `${minutes} 分钟前`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} 小时前`;
  return `${Math.floor(hours / 24)} 天前`;
}

/** 本地重置时刻格式化：`09-24 03:29`。 */
export function formatLocalReset(resetAtMs: number | null | undefined, fallback: string | null): string | null {
  if (resetAtMs != null && Number.isFinite(resetAtMs)) {
    const d = new Date(resetAtMs);
    const pad = (n: number) => String(n).padStart(2, "0");
    return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
  }
  return fallback;
}

export function clampPct(v: number): number {
  return Math.max(0, Math.min(100, Math.round(v)));
}

/**
 * 进度条与节奏刻度共用计算（主面板用量页与左键托盘浮窗 100% 一致）。
 */
export function computeQuotaMetrics(
  row: BalanceRow,
  display: UsageDisplay,
  nowMs: number,
): {
  usedPct: number;
  shownPct: number;
  tone: "green" | "amber" | "red";
  elapsedPct: number | null;
  markerPct: number | null;
  paceState: "normal" | "fast" | "hot" | null;
  paceTooltip: string | null;
} | null {
  if (row.pct == null) return null;
  const usedPct = clampPct(row.pct);
  const shownPct = display === "left" ? 100 - usedPct : usedPct;
  const tone: "green" | "amber" | "red" =
    usedPct >= 90 ? "red" : usedPct >= 70 ? "amber" : "green";

  let elapsedPct: number | null = null;
  let markerPct: number | null = null;
  let paceState: "normal" | "fast" | "hot" | null = null;
  let paceTooltip: string | null = null;

  if (row.window_secs != null && row.window_secs > 0 && row.reset_at_ms != null) {
    const remainMs = row.reset_at_ms - nowMs;
    const windowMs = row.window_secs * 1000;
    if (remainMs > 0 && remainMs <= windowMs) {
      elapsedPct = Math.max(0, Math.min(100, ((windowMs - remainMs) / windowMs) * 100));
      const elapsedRound = Math.round(elapsedPct);
      const ahead = usedPct - elapsedPct;
      if (ahead >= 20) {
        paceState = "hot";
      } else if (ahead > 0) {
        paceState = "fast";
      } else {
        paceState = "normal";
      }
      markerPct = display === "left" ? 100 - elapsedPct : elapsedPct;
      const paceLabel =
        paceState === "hot" ? "消耗过快（领先 ≥20%）" : paceState === "fast" ? "消耗偏快" : "消耗正常";
      const remainTarget = 100 - elapsedRound;
      paceTooltip =
        display === "left"
          ? `已过周期 ${elapsedRound}%（均衡剩余约 ${remainTarget}%）· ${paceLabel}`
          : `已过周期 ${elapsedRound}% · ${paceLabel}`;
    }
  }

  return { usedPct, shownPct, tone, elapsedPct, markerPct, paceState, paceTooltip };
}

export default function QuotaMeter({
  row,
  display,
  compact = false,
  nowMs,
}: {
  row: BalanceRow;
  display: UsageDisplay;
  compact?: boolean;
  nowMs: number;
}) {
  const m = computeQuotaMetrics(row, display, nowMs);
  if (!m) return null;

  return (
    <div
      className={`qm-track ${compact ? "qm-compact" : ""}`}
      role="progressbar"
      aria-label={row.label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={m.shownPct}
      title={m.paceTooltip ?? `${row.label}：已用 ${m.usedPct}% / 剩余 ${100 - m.usedPct}%`}
    >
      <div
        className={`qm-fill qm-tone-${m.tone}`}
        style={{ width: `${m.shownPct}%` }}
      />
      {m.markerPct != null && (
        <span
          className={`qm-pace qm-pace-${m.paceState ?? "normal"}`}
          style={{ left: `calc(${m.markerPct.toFixed(1)}% - 1px)` }}
          title={m.paceTooltip ?? undefined}
        />
      )}
    </div>
  );
}
