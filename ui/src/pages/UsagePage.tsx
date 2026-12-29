import { useEffect, useState } from "react";
import QuotaMeter, {
  computeQuotaMetrics,
  formatCountdown,
  formatFetchedAge,
  formatLocalReset,
} from "../components/QuotaMeter";
import {
  hasMultiKeyPool,
  PRESET_META,
  type BalanceRow,
  type Preset,
  type RouteKeyBalance,
  type RouteBalance,
  type Status,
  type UsageDisplay,
} from "../types";

function presetBadge(preset: Preset | undefined) {
  const key: Preset = preset && preset in PRESET_META ? preset : "generic";
  return PRESET_META[key];
}

function parseBalanceDisplay(row: BalanceRow): { amount: string; available: boolean } {
  const raw = row.detail ?? row.text ?? "";
  const unavailable = raw.includes("不可用");
  const amount = raw.replace("（不可用）", "").replace("余额", "").trim() || "—";
  return { amount, available: !unavailable };
}

export default function UsagePage({
  status,
  balances,
  entryOrder,
  usageDisplay,
  onChangeDisplay,
  onRefreshAll,
  onRefreshEntry,
  onGoSettings,
}: {
  status: Status | null;
  balances: RouteBalance[];
  entryOrder?: string[];
  usageDisplay: UsageDisplay;
  onChangeDisplay: (mode: UsageDisplay) => void;
  onRefreshAll: () => void;
  onRefreshEntry: (entryKey: string) => Promise<void>;
  onGoSettings: () => void;
}) {
  const [nowMs, setNowMs] = useState(() => Date.now());
  const [busyKey, setBusyKey] = useState<string | null>(null);

  useEffect(() => {
    const timer = setInterval(() => setNowMs(Date.now()), 30_000);
    return () => clearInterval(timer);
  }, []);

  const stats = status?.stats;
  const entryStatsMap = stats?.entry_stats ?? {};
  const orderMap = new Map((entryOrder ?? []).map((key, idx) => [key, idx]));

  const orderedBalances = [...balances].sort((a, b) => {
    const ai = orderMap.get(a.name);
    const bi = orderMap.get(b.name);
    if (ai !== undefined && bi !== undefined) return ai - bi;
    if (ai !== undefined) return -1;
    if (bi !== undefined) return 1;
    return a.name.localeCompare(b.name);
  });

  const handleRefreshOne = async (key: string) => {
    setBusyKey(key);
    try {
      await onRefreshEntry(key);
    } finally {
      setBusyKey((cur) => (cur === key ? null : cur));
    }
  };

  const renderBalanceRows = (rows: BalanceRow[], balanceHero: boolean) => {
    const isBalance = balanceHero || rows.every((r) => r.pct == null);
    if (isBalance) {
      return (
        <div className="usage-balance-hero">
          {rows.map((r, i) => {
            const parsed = parseBalanceDisplay(r);
            return (
              <div className="usage-balance-item" key={i}>
                <span className="hint">{r.label}</span>
                <div className="usage-balance-figure">{parsed.amount}</div>
                <span className={`pill ${parsed.available ? "pill-ok" : "pill-warn"}`}>
                  {parsed.available ? "可用" : "不可用"}
                </span>
              </div>
            );
          })}
        </div>
      );
    }
    return (
      <div className="usage-plan-table">
        <div className="usage-plan-row usage-plan-header">
          <span>窗口</span>
          <span>进度与节奏线</span>
          <span className="usage-col-pct">{usageDisplay === "left" ? "剩余" : "已用"}</span>
          <span className="usage-col-detail">明细</span>
          <span className="usage-col-reset">倒计时 · 重置</span>
        </div>
        {rows.map((r, i) => {
          const metrics = computeQuotaMetrics(r, usageDisplay, nowMs);
          const countdown = formatCountdown(r.reset_at_ms, nowMs);
          const resetText = formatLocalReset(r.reset_at_ms, r.reset);
          return (
            <div className="usage-plan-row" key={i}>
              <span className="usage-col-label">{r.label}</span>
              <div className="usage-col-meter">
                {metrics ? (
                  <QuotaMeter row={r} display={usageDisplay} nowMs={nowMs} />
                ) : (
                  <span className="hint">—</span>
                )}
              </div>
              <span className={`usage-col-pct ${metrics ? `qm-text-${metrics.tone}` : ""}`}>
                {metrics ? `${metrics.shownPct}%` : "—"}
              </span>
              <span className="usage-col-detail">{r.detail ?? "—"}</span>
              <span className="usage-col-reset">
                {countdown ? <strong>{countdown}</strong> : null}
                {countdown && resetText ? " · " : ""}
                {resetText ?? (!countdown ? "—" : "")}
              </span>
            </div>
          );
        })}
      </div>
    );
  };

  const renderKeyGroup = (k: RouteKeyBalance) => {
    const age = formatFetchedAge(nowMs, k.fetchedAtMs);
    const cooldownActive = k.cooldownUntilMs != null && k.cooldownUntilMs > nowMs;
    return (
      <div className="usage-key-group" key={k.keyId} data-key-id={k.keyId}>
        <div className="usage-key-head">
          <strong>{k.label || k.keyId}</strong>
          <span className={`pill ${k.enabled ? "pill-ok" : "pill-muted"}`}>{k.enabled ? "启用" : "已停用"}</span>
          <span className="hint">优先级 {k.priority}</span>
          <span className="hint mono">{k.configured ? (k.masked ?? "***") : "未配置 Key"}</span>
          {cooldownActive && (
            <span className="pill pill-warn">冷却中 · {formatCountdown(k.cooldownUntilMs, nowMs)}</span>
          )}
        </div>
        <div className="usage-key-meta hint">
          <span>{age ? `更新于 ${age}` : '尚无更新时间'}</span>
          {k.status && k.status !== "ok" && <span className="usage-key-status">状态：{k.status}</span>}
        </div>
        <div className="usage-key-rows">
          {k.rows && k.rows.length > 0 ? (
            renderBalanceRows(k.rows, false)
          ) : (
            <div className="usage-status">{k.status ?? (k.configured ? "未知用量" : "未配置 API Key")}</div>
          )}
        </div>
      </div>
    );
  };
  return (
    <div className="page-body">
      <div className="page-head">
        <div>
          <h2>用量</h2>
          <p className="page-subtitle">全部已启用入口的套餐窗口、余额与运行诊断（默认展示已用口径）</p>
        </div>
        <div className="usage-head-actions">
          <div className="segmented" role="group" aria-label="用量展示口径">
            <button
              className={`seg-btn ${usageDisplay === "used" ? "active" : ""}`}
              aria-pressed={usageDisplay === "used"}
              onClick={() => onChangeDisplay("used")}
            >
              已用 %
            </button>
            <button
              className={`seg-btn ${usageDisplay === "left" ? "active" : ""}`}
              aria-pressed={usageDisplay === "left"}
              onClick={() => onChangeDisplay("left")}
            >
              剩余 %
            </button>
          </div>
          <button onClick={onRefreshAll}>全部刷新</button>
        </div>
      </div>

      <div className="stat-cards">
        <div className="stat-card">
          <div className="stat-num">{stats?.requests ?? "-"}</div>
          <div className="stat-label">请求</div>
        </div>
        <div className="stat-card">
          <div className="stat-num">{stats?.rewritten_requests ?? "-"}</div>
          <div className="stat-label">改写</div>
        </div>
        <div className="stat-card">
          <div className="stat-num">{stats?.upstream_errors ?? "-"}</div>
          <div className="stat-label">上游错误</div>
        </div>
      </div>

      {orderedBalances.length === 0 ? (
        <div className="card">
          <div className="usage-empty">
            <p className="hint">尚未配置任何已启用的上游入口。</p>
            <button className="primary" onClick={onGoSettings}>
              前往设置添加入口
            </button>
          </div>
        </div>
      ) : (
        orderedBalances.map((b) => {
          const badge = presetBadge(b.preset);
          const age = formatFetchedAge(nowMs, b.fetched_at_ms);
          const st = entryStatsMap[b.name];
          const isBalance =
            b.kind === "balance" ||
            (b.rows != null && b.rows.length > 0 && b.rows.every((r) => r.pct == null));
          const missingKey = b.has_key === false || b.status === "未配置 API Key";
          const isOk = b.status === "ok" && b.rows != null && b.rows.length > 0;
          const isFailed =
            !missingKey &&
            b.status != null &&
            b.status !== "ok" &&
            b.status !== "查询中…" &&
            b.status !== "未配置用量查询";

          return (
            <section className="card usage-entry-card" key={b.name}>
              <div className="usage-entry-head">
                <div className="usage-entry-identity">
                  <span className={`pill ${badge.badgeClass}`}>{badge.label}</span>
                  <strong className="usage-entry-title">{b.display_name || b.name}</strong>
                  <span className="entry-key-badge">{b.name}</span>
                  {age && <span className="hint usage-age">更新于 {age}</span>}
                </div>
                <button
                  className="secondary-subtle usage-mini-btn"
                  disabled={busyKey === b.name}
                  onClick={() => void handleRefreshOne(b.name)}
                >
                  {busyKey === b.name ? "刷新中…" : "刷新"}
                </button>
              </div>

              {hasMultiKeyPool(b) ? (
                b.keys!.length > 0 ? (
                  <div className="usage-key-groups">{b.keys!.map((k) => renderKeyGroup(k))}</div>
                ) : (
                  <div className="usage-entry-empty">
                    <span className="hint">Key 池为空，当前入口无可用 Key，请求将被拒绝。可在设置中恢复默认 Key 或添加 Key。</span>
                    <button className="link-btn" onClick={onGoSettings}>
                      前往设置配置 Key →
                    </button>
                  </div>
                )
              ) : missingKey ? (
                <div className="usage-entry-empty">
                  <span className="hint">未配置受控 API Key，暂不查询上游用量。</span>
                  <button className="link-btn" onClick={onGoSettings}>
                    前往设置配置 Key →
                  </button>
                </div>
              ) : isOk ? (
                renderBalanceRows(b.rows!, isBalance)
              ) : isFailed ? (
                <div className="usage-entry-empty">
                  <span className="msg err inline-msg">{b.status}</span>
                  <button
                    className="secondary-subtle usage-mini-btn"
                    disabled={busyKey === b.name}
                    onClick={() => void handleRefreshOne(b.name)}
                  >
                    重试
                  </button>
                </div>
              ) : (
                <div className="usage-status">{b.status ?? "查询中…"}</div>
              )}

              {(st || b.raw) && (
                <div className="usage-disclosures">
                  {st && (
                    <details className="usage-raw">
                      <summary>
                        运行诊断（请求 {st.requests} · 改写 {st.rewritten_requests} · 4xx {st.status_4xx} · 5xx{" "}
                        {st.status_5xx}）
                      </summary>
                      <div className="usage-diag-body">
                        <span className="hint">
                          上游错误 {st.upstream_errors} · 请求 {st.requests} · 改写 {st.rewritten_requests} · 4xx{" "}
                          {st.status_4xx} · 5xx {st.status_5xx}
                        </span>
                        {st.last_error_status != null && (
                          <div className="entry-stats-err">
                            最近错误 HTTP {st.last_error_status}
                            {st.last_error_summary ? `：${st.last_error_summary}` : ""}
                          </div>
                        )}
                      </div>
                    </details>
                  )}
                  {b.raw && (
                    <details className="usage-raw">
                      <summary>原始数据 JSON</summary>
                      <pre>{b.raw}</pre>
                    </details>
                  )}
                </div>
              )}
            </section>
          );
        })
      )}
    </div>
  );
}
