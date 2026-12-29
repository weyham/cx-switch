import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import QuotaMeter, {
  computeQuotaMetrics,
  formatCountdown,
  formatFetchedAge,
} from "./components/QuotaMeter";
import {
  hasMultiKeyPool,
  PRESET_META,
  type AutoQueueState,
  type BalanceRow,
  type Preset,
  type RouteBalance,
  type RouteKeyBalance,
  type Status,
  type UsageDisplay,
} from "./types";

function presetBadge(preset: Preset | undefined) {
  const key: Preset = preset && preset in PRESET_META ? preset : "generic";
  return PRESET_META[key];
}

function balanceAmount(row: BalanceRow): { amount: string; available: boolean } {
  const raw = row.detail ?? row.text ?? "";
  return {
    amount: raw.replace("（不可用）", "").replace("余额", "").trim() || "—",
    available: !raw.includes("不可用"),
  };
}

export default function UsagePopover() {
  const [status, setStatus] = useState<Status | null>(null);
  const [codexRunning, setCodexRunning] = useState<boolean | null>(null);
  const [balances, setBalances] = useState<RouteBalance[]>([]);
  const [usageDisplay, setUsageDisplay] = useState<UsageDisplay>("used");
  const [refreshing, setRefreshing] = useState(false);
  const [nowMs, setNowMs] = useState(() => Date.now());
  const lastAutoRefreshRef = useRef(0);

  const loadSnapshot = useCallback(async () => {
    setNowMs(Date.now());
    const [stRes, balRes, qRes] = await Promise.allSettled([
      invoke<Status>("get_status"),
      invoke<{ usage_display?: UsageDisplay; routes: RouteBalance[] }>("get_balances"),
      invoke<AutoQueueState>("get_auto_repair_queue"),
    ]);
    if (stRes.status === "fulfilled") setStatus(stRes.value);
    if (balRes.status === "fulfilled") {
      setBalances(balRes.value.routes ?? []);
      if (balRes.value.usage_display === "used" || balRes.value.usage_display === "left") {
        setUsageDisplay(balRes.value.usage_display);
      }
    }
    if (qRes.status === "fulfilled") setCodexRunning(qRes.value.codex_running);
  }, []);

  useEffect(() => {
    void loadSnapshot();
    const unlistenOpen = listen("usage-popover-opened", () => {
      // 先立即展示本地缓存（零白屏/零闪烁），再按 15s 节流触发一次后台刷新。
      void loadSnapshot();
      const now = Date.now();
      if (now - lastAutoRefreshRef.current >= 15_000) {
        lastAutoRefreshRef.current = now;
        void invoke("refresh_balances").catch(() => {
          /* 忽略瞬时错误 */
        });
      }
    });
    const unlistenBal = listen("balance-updated", () => void loadSnapshot());
    const unlistenDisp = listen<{ mode?: string }>("usage-display-changed", ({ payload }) => {
      if (payload?.mode === "used" || payload?.mode === "left") {
        setUsageDisplay(payload.mode);
      }
    });
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        void invoke("hide_usage_popover");
      }
    };
    window.addEventListener("keydown", onKeyDown);
    const tick = setInterval(() => setNowMs(Date.now()), 30_000);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      clearInterval(tick);
      void unlistenOpen.then((f) => f());
      void unlistenBal.then((f) => f());
      void unlistenDisp.then((f) => f());
    };
  }, [loadSnapshot]);

  const handleRefresh = async () => {
    setRefreshing(true);
    try {
      await invoke("refresh_balances");
      setTimeout(() => {
        void loadSnapshot();
        setRefreshing(false);
      }, 1500);
    } catch {
      setRefreshing(false);
    }
  };

  const handleOpenPanel = () => {
    void invoke("open_main_panel");
  };

  const handleChangeDisplay = async (mode: UsageDisplay) => {
    setUsageDisplay(mode);
    try {
      await invoke("set_usage_display", { mode });
    } catch {
      /* 忽略瞬时错误 */
    }
  };

  const proxyRunning = Boolean(status?.running);
  const stats = status?.stats;

  return (
    <div className="pop-shell">
      <header className="pop-header">
        <div className="pop-brand">
          <img className="pop-icon" src="/favicon.png" alt="Codex Switch" />
          <span className="pop-title">Codex Switch</span>
          <span
            className={`pop-dot-pill ${proxyRunning ? "ok" : "down"}`}
            title={proxyRunning ? "代理运行中" : "代理未运行"}
          >
            <i />
            代理
          </span>
          <span
            className={`pop-dot-pill ${codexRunning ? "ok" : "idle"}`}
            title={codexRunning === null ? "检测中" : codexRunning ? "Codex 运行中" : "Codex 未运行"}
          >
            <i />
            Codex
          </span>
        </div>
        <div className="pop-header-actions">
          <button
            className="pop-icon-btn"
            title="刷新全部用量"
            aria-label="刷新全部用量"
            disabled={refreshing}
            onClick={() => void handleRefresh()}
          >
            ↻
          </button>
          <button
            className="pop-icon-btn"
            title="打开主面板"
            aria-label="打开主面板"
            onClick={handleOpenPanel}
          >
            ↗
          </button>
        </div>
      </header>

      <div className="pop-stats">
        请求 <strong>{stats?.requests ?? "-"}</strong> · 改写 <strong>{stats?.rewritten_requests ?? "-"}</strong> · 上游错误{" "}
        <strong>{stats?.upstream_errors ?? "-"}</strong>
      </div>

      <div className="pop-list">
        {balances.length === 0 ? (
          <div className="pop-empty">暂无已启用入口</div>
        ) : (
          balances.map((b) => {
            const badge = presetBadge(b.preset);
            const age = formatFetchedAge(nowMs, b.fetched_at_ms);
            const isBalance =
              b.kind === "balance" ||
              (b.rows != null && b.rows.length > 0 && b.rows.every((r) => r.pct == null));
            const missingKey = b.has_key === false || b.status === "未配置 API Key";
            const isOk = b.status === "ok" && b.rows != null && b.rows.length > 0;
            return (
              <div className="pop-entry" key={b.name}>
                <div className="pop-entry-head">
                  <span className={`pill pop-preset ${badge.badgeClass}`}>{badge.label}</span>
                  <span className="pop-entry-name">{b.display_name || b.name}</span>
                  {age && <span className="pop-age">{age}</span>}
                </div>

                {hasMultiKeyPool(b) ? (
                  b.keys!.length > 0 ? (
                    <div className="pop-key-groups">
                      {b.keys!.map((k: RouteKeyBalance) => (
                        <div className="pop-key-block" key={k.keyId} data-key-id={k.keyId}>
                          <div className="pop-key-head">
                            <strong>{k.label || k.keyId}</strong>
                            <span className="hint">{k.enabled ? "启用" : "停用"} · {k.configured ? (k.masked ?? "***") : "未配置"}</span>
                            {k.cooldownUntilMs != null && k.cooldownUntilMs > nowMs && (
                              <span className="pill pill-warn">冷却中</span>
                            )}
                          </div>
                          {k.rows && k.rows.length > 0 ? (
                            <div className="pop-quota-rows">
                              {k.rows.map((r, i) => {
                                const m = computeQuotaMetrics(r, usageDisplay, nowMs);
                                return (
                                  <div className="pop-quota-row" key={i}>
                                    <span className="pop-q-label">{r.label}</span>
                                    <div className="pop-q-meter">{m ? <QuotaMeter row={r} display={usageDisplay} compact nowMs={nowMs} /> : null}</div>
                                    <span className="pop-q-pct">{m ? `${m.shownPct}%` : (r.text || r.detail || "—")}</span>
                                    <span className="pop-q-cd">{formatCountdown(r.reset_at_ms, nowMs) ?? ""}</span>
                                  </div>
                                );
                              })}
                            </div>
                          ) : (
                            <div className="pop-status">{k.status ?? "查询中…"}</div>
                          )}
                        </div>
                      ))}
                    </div>
                  ) : (
                    <div className="pop-status">Key 池为空，无可用 Key（请在设置中恢复默认 Key 或添加 Key）</div>
                  )
                ) : missingKey ? (
                  <div className="pop-status">未配置 API Key</div>
                ) : isOk ? (
                  isBalance ? (
                    <div className="pop-balance-row">
                      {b.rows!.map((r, i) => {
                        const amt = balanceAmount(r);
                        return (
                          <div className="pop-balance-item" key={i}>
                            <span className="pop-balance-val">{amt.amount}</span>
                            <span className={`pill ${amt.available ? "pill-ok" : "pill-warn"}`}>
                              {amt.available ? "可用" : "不可用"}
                            </span>
                          </div>
                        );
                      })}
                    </div>
                  ) : (
                    <div className="pop-quota-rows">
                      {b.rows!.map((r, i) => {
                        const m = computeQuotaMetrics(r, usageDisplay, nowMs);
                        const cd = formatCountdown(r.reset_at_ms, nowMs);
                        return (
                          <div className="pop-quota-row" key={i}>
                            <span className="pop-q-label">{r.label}</span>
                            <div className="pop-q-meter">
                              {m ? <QuotaMeter row={r} display={usageDisplay} compact nowMs={nowMs} /> : null}
                            </div>
                            <span className={`pop-q-pct ${m ? `qm-text-${m.tone}` : ""}`}>
                              {m ? `${m.shownPct}%` : "—"}
                            </span>
                            <span className="pop-q-cd">{cd ?? ""}</span>
                          </div>
                        );
                      })}
                    </div>
                  )
                ) : (
                  <div className="pop-status pop-status-err">{b.status ?? "查询中…"}</div>
                )}
              </div>
            );
          })
        )}
      </div>

      <footer className="pop-footer">
        <div className="segmented compact" role="group" aria-label="浮窗展示口径">
          <button
            className={`seg-btn ${usageDisplay === "used" ? "active" : ""}`}
            aria-pressed={usageDisplay === "used"}
            onClick={() => void handleChangeDisplay("used")}
          >
            已用
          </button>
          <button
            className={`seg-btn ${usageDisplay === "left" ? "active" : ""}`}
            aria-pressed={usageDisplay === "left"}
            onClick={() => void handleChangeDisplay("left")}
          >
            剩余
          </button>
        </div>
        <button className="link-btn pop-open-link" onClick={handleOpenPanel}>
          打开面板
        </button>
      </footer>
    </div>
  );
}
