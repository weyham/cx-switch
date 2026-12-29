import AboutPage from "../pages/AboutPage";
import SettingsPage from "../pages/SettingsPage";
import type { ComponentProps, ReactNode } from "react";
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
  const settingsPageProps: Omit<ComponentProps<typeof SettingsPage>, "section"> = {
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
  };
  const aboutPageProps: Omit<ComponentProps<typeof AboutPage>, "section"> = {
    appInfo,
    busy: updateBusy,
    message: updateMessage,
    messageKind: updateMessageKind,
    onCheck: onCheckUpdate,
    onDownload: onDownloadUpdate,
    onInstall: onInstallUpdate,
    onOpenExternal,
    compatReport,
    compatBusy,
    compatCopied,
    onRunCompatCheck,
    onCopyCompatSummary,
  };

  // 四类 pane 实例常驻挂载，非活动区 hidden + inert 隔离；草稿随设置会话保留，子弹窗仍按 editingRow 条件挂载（关闭即销毁密钥草稿）。
  const paneContent: Record<SettingsTab, ReactNode> = {
    general: <SettingsPage {...settingsPageProps} section="general" />,
    entries: <SettingsPage {...settingsPageProps} section="entries" />,
    compat: <AboutPage {...aboutPageProps} section="compat" />,
    about: <AboutPage {...aboutPageProps} section="about" />,
  };

  return (
    <div className="settings-panel-main">
      <header className="settings-panel-head">
        <h3>{currentLabel}</h3>
      </header>
      <div className="settings-panel-body">
        {SETTINGS_NAV.map(([key]) => {
          const active = key === activeTab;
          return (
            <div
              key={key}
              className="settings-pane"
              data-settings-pane={key}
              hidden={!active}
              inert={!active}
              aria-hidden={!active}
              style={active ? undefined : { display: "none" }}
            >
              {paneContent[key]}
            </div>
          );
        })}
      </div>
    </div>
  );
}
