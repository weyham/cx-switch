import type { AppInfo, CompatReport, CompatStatus } from "../types";

function compatStatusMeta(status: CompatStatus): { label: string; cls: string } {
  if (status === "error") return { label: "异常", cls: "error" };
  if (status === "warn") return { label: "提示", cls: "" };
  return { label: "正常", cls: "ok" };
}

export default function AboutPage({
  appInfo,
  busy,
  message,
  messageKind,
  onCheck,
  onDownload,
  onInstall,
  onOpenExternal,
  compatReport,
  compatBusy,
  compatCopied,
  onRunCompatCheck,
  onCopyCompatSummary,
  section = "all",
}: {
  appInfo: AppInfo | null;
  busy: boolean;
  message: string | null;
  messageKind?: "ok" | "err";
  onCheck: () => void;
  onDownload: () => void;
  onInstall: () => void;
  onOpenExternal: (url: string) => void;
  compatReport: CompatReport | null;
  compatBusy: boolean;
  compatCopied: boolean;
  onRunCompatCheck: () => void;
  onCopyCompatSummary: () => void;
  section?: "all" | "compat" | "about";
}) {
  const info = appInfo ?? {
    version: "1.1.0",
    product: "Codex Switch",
    repository: "weyham/cx-switch",
    update_source: "GitHub Releases（公开仓）",
    update_status: "未检查",
    update_note: "公开仓 GitHub Releases 签名校验通道：匿名检查更新，通过签名与 SHA-256 校验后方可下载安装。",
    available_version: null,
    release_url: null,
  };
  const overallMeta = compatReport ? compatStatusMeta(compatReport.overall) : null;
  const resolvedMessageKind = messageKind ??
    (info.update_status === "检查失败" || /失败|错误/.test(message ?? "") ? "err" : "ok");
  const manualDownloadUrl = info.update_status === "需手动下载"
    ? (info.release_url || `https://github.com/${info.repository}/releases`)
    : null;
  const showAbout = section === "all" || section === "about";
  const showCompat = section === "all" || section === "compat";
  return (
    <div className={section === "all" ? "page-body" : "settings-section-body"}>
      {showAbout && (
      <>
      <div className="page-head">
        <div>
          <h2>{info.product}</h2>
          <p className="page-subtitle">Codex 任务通信代理</p>
        </div>
        <span className={`status-chip ${info.update_status === "检查失败" ? "error" : info.update_status === "已是最新" ? "ok" : ""}`}>
          {info.update_status}
        </span>
      </div>
      <section className="about-hero card">
        <img className="about-mark-img" src="/favicon.png" alt="Codex Switch" />
        <div>
          <div className="about-title">Codex Switch (CXS)</div>
          <div className="hint">轻量、本地、可审计的 Codex API 代理与任务修复工具</div>
        </div>
      </section>
      <div className="about-grid">
        <div className="card about-item"><span>当前版本</span><strong>{info.version}</strong></div>
        <div className="card about-item">
          <span>GitHub 项目</span>
          <button
            className="link-btn about-repo"
            title="打开仓库页面"
            onClick={() => onOpenExternal(`https://github.com/${info.repository}`)}
          >
            {info.repository}
          </button>
        </div>
      </div>
      <section className="card about-update">
        <div className="card-title">检查更新</div>
        <p className="hint">公开仓 GitHub Releases 更新通道：匿名读取，无需任何授权。</p>
        <div className="about-actions">
          <button className="primary" disabled={busy} onClick={onCheck}>{busy ? "检查中…" : "检查更新"}</button>
          {info.update_status === "有更新" && <button className="secondary" disabled={busy} onClick={onDownload}>下载并校验</button>}
          {info.update_status === "待安装" && <button className="primary" disabled={busy} onClick={onInstall}>安装并重启</button>}
          {manualDownloadUrl && (
            <button className="primary" disabled={busy} onClick={() => onOpenExternal(manualDownloadUrl)}>
              前往 Release 页面手动下载
            </button>
          )}
        </div>
        {manualDownloadUrl && (
          <p className="hint about-note">当前平台不支持自动安装更新，请点击上方按钮从 Release 页面下载安装包。</p>
        )}
        {message && <div className={`msg ${resolvedMessageKind}`} role={resolvedMessageKind === "err" ? "alert" : "status"}>{message}</div>}
        {info.available_version && <p className="hint about-note">可用版本：{info.available_version}</p>}
      </section>
      </>
      )}
      {showCompat && (
      <section className="card about-update">
        <div className="card-head-row">
          <div className="card-title">Codex 兼容自检</div>
          {overallMeta && (
            <span className={`status-chip ${overallMeta.cls}`}>
              {compatReport && compatReport.drift_count > 0
                ? `发现 ${compatReport.drift_count} 项结构变化`
                : overallMeta.label}
            </span>
          )}
        </div>
        <p className="hint">
          {compatReport
            ? `Codex 版本：${compatReport.codex_version} · 上次检查：${compatReport.checked_at}`
            : "尚未运行自检。自检全程纯只读、零网络，脱敏摘要不含本机路径、线程 ID 或凭据。"}
        </p>
        <div className="about-actions">
          <button className="primary" disabled={compatBusy} onClick={onRunCompatCheck}>
            {compatBusy ? "自检中…" : "立即自检"}
          </button>
          {compatReport && (
            <button disabled={compatBusy} onClick={onCopyCompatSummary}>
              {compatCopied ? "已复制脱敏摘要" : "复制脱敏摘要"}
            </button>
          )}
        </div>
        {compatReport && (
          <div className="repair-result">
            {compatReport.items.map((item) => {
              const meta = compatStatusMeta(item.status);
              return (
                <div className="repair-file" key={item.id}>
                  <div className="repair-file-path">
                    <strong>{item.title}</strong>
                    {item.is_drift && item.status !== "ok" && (
                      <span className="pill pill-warn" style={{ marginLeft: 8 }}>结构变化</span>
                    )}
                  </div>
                  <div className="repair-file-meta">
                    <span className="hint">{item.summary}</span>
                    <span className={`status-chip ${meta.cls}`}>{meta.label}</span>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </section>
      )}
    </div>
  );
}
