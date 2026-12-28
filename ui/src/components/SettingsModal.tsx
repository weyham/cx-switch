import { useEffect, useRef } from "react";
import AboutPage from "../pages/AboutPage";
import SettingsPage from "../pages/SettingsPage";
import type {
  AggregatedModelPreview,
  ApiKeyStatus,
  AppInfo,
  CompatReport,
  EntryRow,
  RuntimeInfo,
  SettingsTab,
  ShimConfig,
} from "../types";

const SETTINGS_NAV: Array<[SettingsTab, string]> = [
  ["general", "全局与接入"],
  ["entries", "上游入口"],
  ["compat", "兼容自检"],
  ["about", "关于与更新"],
];

export default function SettingsModal({
  activeTab,
  onSelectTab,
  onClose,
  updateBadge,
  rows,
  base,
  addr,
  saving,
  message,
  setMessage,
  runtimeInfo,
  runtimeError,
  keyStatuses,
  aggregatedModels,
  multiAgentNote,
  onRefreshKeys,
  onRefreshAggregated,
  onPersistConfig,
  onEditUsage,
  appInfo,
  updateBusy,
  updateMessage,
  updateMessageKind,
  onCheckUpdate,
  onDownloadUpdate,
  onInstallUpdate,
  onOpenExternal,
  compatReport,
  compatBusy,
  compatCopied,
  onRunCompatCheck,
  onCopyCompatSummary,
}: {
  activeTab: SettingsTab;
  onSelectTab: (tab: SettingsTab) => void;
  onClose: () => void;
  updateBadge: { version: string; ready: boolean; manualOnly: boolean } | null;
  rows: EntryRow[];
  base: ShimConfig;
  addr: string | null | undefined;
  saving: boolean;
  message: { kind: "ok" | "err"; text: string } | null;
  setMessage: (m: { kind: "ok" | "err"; text: string } | null) => void;
  runtimeInfo: RuntimeInfo | null;
  runtimeError: string | null;
  keyStatuses: Record<string, ApiKeyStatus>;
  aggregatedModels: AggregatedModelPreview[];
  multiAgentNote: string;
  onRefreshKeys: () => void;
  onRefreshAggregated: () => void;
  onPersistConfig: (nextRows: EntryRow[], nextBase: ShimConfig, okText?: string) => Promise<string | null>;
  onEditUsage: (i: number) => void;
  appInfo: AppInfo | null;
  updateBusy: boolean;
  updateMessage: string | null;
  updateMessageKind?: "ok" | "err";
  onCheckUpdate: () => void;
  onDownloadUpdate: () => void;
  onInstallUpdate: () => void;
  onOpenExternal: (url: string) => void;
  compatReport: CompatReport | null;
  compatBusy: boolean;
  compatCopied: boolean;
  onRunCompatCheck: () => void;
  onCopyCompatSummary: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);

  useEffect(() => {
    const node = dialog.current;
    node?.showModal();
    return () => node?.close();
  }, []);

  const currentLabel = SETTINGS_NAV.find(([key]) => key === activeTab)?.[1] ?? "设置";

  return (
    <dialog
      ref={dialog}
      className="modal settings-modal"
      aria-labelledby="settings-modal-title"
      onCancel={(e) => {
        if (e.target === dialog.current) {
          onClose();
        }
      }}
      onClick={(e) => {
        if (e.target === dialog.current) {
          onClose();
        }
      }}
    >
      <div className="settings-modal-shell">
        <aside className="settings-modal-nav" aria-label="设置分类">
          <div className="settings-modal-nav-title" id="settings-modal-title">设置</div>
          <nav className="settings-modal-tabs">
            {SETTINGS_NAV.map(([key, label]) => (
              <button
                key={key}
                type="button"
                className={`settings-nav-item ${activeTab === key ? "active" : ""}`}
                onClick={() => onSelectTab(key)}
              >
                <span>{label}</span>
                {key === "about" && updateBadge && (
                  <span
                    className="nav-dot"
                    title={
                      updateBadge.ready
                        ? `有更新 ${updateBadge.version} 已就绪，可安装`
                        : `有更新 ${updateBadge.version} 可用`
                    }
                  />
                )}
              </button>
            ))}
          </nav>
        </aside>

        <section className="settings-modal-main">
          <header className="settings-modal-head">
            <h3>{currentLabel}</h3>
            <button
              type="button"
              className="settings-modal-close"
              aria-label="关闭设置"
              title="关闭设置"
              onClick={onClose}
            >
              ×
            </button>
          </header>
          <div className="settings-modal-body">
            {(activeTab === "general" || activeTab === "entries") && (
              <SettingsPage
                section={activeTab}
                rows={rows}
                base={base}
                addr={addr}
                saving={saving}
                message={message}
                setMessage={setMessage}
                runtimeInfo={runtimeInfo}
                runtimeError={runtimeError}
                keyStatuses={keyStatuses}
                aggregatedModels={aggregatedModels}
                multiAgentNote={multiAgentNote}
                onRefreshKeys={onRefreshKeys}
                onRefreshAggregated={onRefreshAggregated}
                onPersistConfig={onPersistConfig}
                onEditUsage={onEditUsage}
              />
            )}
            {(activeTab === "compat" || activeTab === "about") && (
              <AboutPage
                section={activeTab}
                appInfo={appInfo}
                busy={updateBusy}
                message={updateMessage}
                messageKind={updateMessageKind}
                onCheck={onCheckUpdate}
                onDownload={onDownloadUpdate}
                onInstall={onInstallUpdate}
                onOpenExternal={onOpenExternal}
                compatReport={compatReport}
                compatBusy={compatBusy}
                compatCopied={compatCopied}
                onRunCompatCheck={onRunCompatCheck}
                onCopyCompatSummary={onCopyCompatSummary}
              />
            )}
          </div>
        </section>
      </div>
    </dialog>
  );
}
