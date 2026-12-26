import type { RouteBalance, Status } from "../types";

export default function UsagePage({
  status,
  balances,
  entryOrder,
  onRefresh,
}: {
  status: Status | null;
  balances: RouteBalance[];
  entryOrder?: string[];
  onRefresh: () => void;
}) {
  const stats = status?.stats;
  const orderMap = new Map((entryOrder ?? []).map((key, idx) => [key, idx]));
  const entryStats = Object.entries(stats?.entry_stats ?? {}).sort(([a], [b]) => {
    const ai = orderMap.get(a);
    const bi = orderMap.get(b);
    if (ai !== undefined && bi !== undefined) return ai - bi;
    if (ai !== undefined) return -1;
    if (bi !== undefined) return 1;
    return a.localeCompare(b);
  });
  return (
    <div className="page-body">
      <div className="page-head">
        <h2>用量</h2>
        <button onClick={onRefresh}>刷新</button>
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

      {entryStats.length > 0 && (
        <section className="card">
          <div className="card-title">入口运行诊断</div>
          <p className="hint">按入口统计本次启动以来的请求、改写、4xx/5xx 与最近脱敏错误摘要（不含正文与凭据）。</p>
          <div className="entry-stats-list">
            {entryStats.map(([key, st]) => (
              <div className="entry-stats-row" key={key}>
                <div className="entry-stats-head">
                  <strong className="entry-stats-key">{key}</strong>
                  <span className="hint">
                    请求 {st.requests} · 改写 {st.rewritten_requests} · 4xx {st.status_4xx} · 5xx {st.status_5xx}
                  </span>
                </div>
                {st.last_error_status != null && (
                  <div className="entry-stats-err">
                    最近错误 HTTP {st.last_error_status}
                    {st.last_error_summary ? `：${st.last_error_summary}` : ""}
                  </div>
                )}
              </div>
            ))}
          </div>
        </section>
      )}

      <p className="hint">
        每个上游入口的余额/额度详情（5 小时 / 周 / 月窗口与重置时间，以接口实际返回为准）。已配置受控 API Key 的入口将自动定时查询。
      </p>

      {balances.filter((b) => b.status !== null).map((b) => (
        <div className="card" key={b.name}>
          <div className="card-title">{b.name}</div>
          {b.status === "ok" && b.rows ? (
            <div className="usage-rows">
              {b.rows.map((r, i) => (
                <div className="usage-row" key={i}>
                  <span className="usage-label">{r.label}</span>
                  {r.pct !== null && (
                    <span className="usage-bar">
                      <span
                        className={`usage-fill ${r.pct >= 80 ? "hot" : ""}`}
                        style={{ width: `${Math.min(100, r.pct)}%` }}
                      />
                    </span>
                  )}
                  <span className="usage-value">
                    {r.pct !== null ? `${r.pct}%` : ""}
                    {r.detail ? ` · ${r.detail}` : ""}
                    {r.reset ? ` · ${r.reset} 重置` : ""}
                  </span>
                </div>
              ))}
            </div>
          ) : (
            <div className="usage-status">{b.status}</div>
          )}
          {b.raw && (
            <details className="usage-raw">
              <summary>原始数据</summary>
              <pre>{b.raw}</pre>
            </details>
          )}
        </div>
      ))}
    </div>
  );
}
