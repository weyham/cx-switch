import AboutPage from "../pages/AboutPage";
import SettingsPage from "../pages/SettingsPage";
import { SETTINGS_NAV } from "../types";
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

export default function SettingsPanel({
  activeTab,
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
  const currentLabel = SETTINGS_NAV.find(([key]) => key === activeTab)?.[1] ?? "设置";

  return (
    <div className="settings-panel-main">
      <header className="settings-panel-head">
        <h3>{currentLabel}</h3>
      </header>
      <div className="settings-panel-body">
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
    </div>
  );
}
