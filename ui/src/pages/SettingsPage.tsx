import { useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import CopyIconButton from "../components/CopyIconButton";
import EntryEditorModal from "../components/EntryEditorModal";
import {
  balanceSummary,
  exportRoutesPayload,
  inferEffectivePreset,
  parseRoutesImport,
  PRESET_META,
  toConfig,
  toEntryRows,
  type AggregatedModelPreview,
  type ApiKeyStatus,
  type DesktopApplyResult,
  type EntryRow,
  type RuntimeInfo,
  type ShimConfig,
} from "../types";

function newBlankEntry(): EntryRow {
  return {
    key: "",
    isNew: true,
    display_name: "",
    enabled: true,
    preset: "",
    upstream: "",
    models: [],
    web_search: "note",
    web_search_note_max: "",
    multi_image_tool_mode: "",
    image_slim_threshold_mb: "",
    image_slim_keep_recent: "",
    strip_encrypted_reasoning: false,
    balance: null,
    keys: undefined,
  };
}

export default function SettingsPage({
  rows,
  base,
  addr: _addr,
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
  section = "all",
}: {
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
  section?: "all" | "general" | "entries";
}) {
  const [globalDraft, setGlobalDraft] = useState<ShimConfig>(base);
  const [globalDirty, setGlobalDirty] = useState(false);
  const [editingIndex, setEditingIndex] = useState<number | "new" | null>(null);
  const [syncBusy, setSyncBusy] = useState(false);
  const [syncMsg, setSyncMsg] = useState<{ kind: "ok" | "err"; text: string } | null>(null);
  const [optimisticRows, setOptimisticRows] = useState<EntryRow[] | null>(null);
  const [dragState, setDragState] = useState<{ from: number; slot: number } | null>(null);
  const cardRefs = useRef<Array<HTMLDivElement | null>>([]);

  const displayRows = optimisticRows ?? rows;
  const effectiveGlobal = globalDirty ? globalDraft : base;

  const commitReorder = async (from: number, toIndex: number) => {
    if (saving || from === toIndex || toIndex < 0 || toIndex >= displayRows.length) return;
    const nextRows = [...displayRows];
    const [moved] = nextRows.splice(from, 1);
    nextRows.splice(toIndex, 0, moved);
    setOptimisticRows(nextRows);
    try {
      await onPersistConfig(nextRows, base, "已调整入口顺序，代理与聚合预览已更新");
    } finally {
      setOptimisticRows(null);
    }
  };

  const computeDropSlot = (clientY: number): number => {
    const count = displayRows.length;
    for (let idx = 0; idx < count; idx++) {
      const el = cardRefs.current[idx];
      if (!el) continue;
      const rect = el.getBoundingClientRect();
      if (clientY < rect.top + rect.height / 2) {
        return idx;
      }
    }
    return count;
  };

  const finishDrag = (e: React.PointerEvent<HTMLButtonElement>, commit: boolean) => {
    try {
      if (e.currentTarget.hasPointerCapture(e.pointerId)) {
        e.currentTarget.releasePointerCapture(e.pointerId);
      }
    } catch {
      /* 忽略指针释放异常 */
    }
    const current = dragState;
    setDragState(null);
    if (!commit || !current) return;
    const toIndex = current.slot > current.from ? current.slot - 1 : current.slot;
    if (toIndex !== current.from) {
      void commitReorder(current.from, toIndex);
    }
  };

  const patchGlobal = (partial: Partial<ShimConfig>) => {
    setGlobalDraft((prev) => ({ ...(globalDirty ? prev : base), ...partial }));
    setGlobalDirty(true);
  };

  const handleSaveGlobal = async () => {
    const err = await onPersistConfig(rows, effectiveGlobal, "全局设置已保存，代理已重启");
    if (!err) setGlobalDirty(false);
  };

  const handleToggleEnabled = async (idx: number) => {
    const nextRows = rows.map((r, i) => (i === idx ? { ...r, enabled: !r.enabled } : r));
    const label = rows[idx].display_name || rows[idx].key;
    await onPersistConfig(nextRows, base, `已${nextRows[idx].enabled ? "启用" : "停用"}入口「${label}」`);
  };

  const handleRemoveEntry = async (idx: number) => {
    const target = rows[idx];
    if (!target) return;
    const label = target.display_name || target.key;
    if (!window.confirm(`确定删除上游入口「${label}」？其 key「${target.key}」将退役并永久禁止复用。`)) {
      return;
    }
    const nextRows = rows.filter((_, i) => i !== idx);
    const nextRetired =
      !target.isNew && target.key.trim()
        ? Array.from(new Set([...(base.retired_entry_keys ?? []), target.key.trim()])).sort()
        : (base.retired_entry_keys ?? []);
    const nextBase: ShimConfig = { ...base, retired_entry_keys: nextRetired };
    await onPersistConfig(nextRows, nextBase, `已删除入口「${label}」（key 已退役）`);
  };

  const handleSaveModal = async (edited: EntryRow, pendingApiKey: string): Promise<string | null> => {
    const normalized: EntryRow = {
      ...edited,
      key: edited.key.trim(),
      isNew: false,
    };
    const nextRows =
      editingIndex === "new"
        ? [...rows, normalized]
        : rows.map((r, i) => (i === editingIndex ? normalized : r));

    // 先保存 config.json 成功，再走独立 IPC 写入受控 API Key（严禁把 Key 写进 config.json）。
    const cfgErr = await onPersistConfig(
      nextRows,
      base,
      pendingApiKey
        ? `入口「${normalized.display_name || normalized.key}」已保存，正在写入受控 API Key…`
        : `入口「${normalized.display_name || normalized.key}」已保存，代理已重启`,
    );
    if (cfgErr) return cfgErr;

    if (pendingApiKey) {
      try {
        await invoke("set_entry_api_key", { entryKey: normalized.key, keyId: "default", apiKey: pendingApiKey });
        onRefreshKeys();
        setMessage({
          kind: "ok",
          text: `入口「${normalized.display_name || normalized.key}」与受控 API Key 已保存，代理已重启`,
        });
      } catch (e) {
        const msg = `入口配置已保存，但 API Key 写入失败：${e}`;
        setMessage({ kind: "err", text: msg });
        return msg;
      }
    }
    return null;
  };

  const handleGenerateCatalogOnly = async () => {
    setSyncBusy(true);
    setSyncMsg(null);
    try {
      const res = await invoke<DesktopApplyResult>("sync_codex_desktop_config", {
        writeConfigToml: false,
        defaultModel: null,
      });
      setSyncMsg({
        kind: "ok",
        text: `已生成模型目录文件（${res.model_count} 个模型，未改动 config.toml）：${res.catalog_path}`,
      });
      onRefreshAggregated();
    } catch (e) {
      setSyncMsg({ kind: "err", text: `生成目录失败：${e}` });
    } finally {
      setSyncBusy(false);
    }
  };

  const listenAddr = base.listen.trim();
  const codexBaseUrl = `http://${listenAddr}/v1`;

  const editingRow =
    editingIndex === "new"
      ? newBlankEntry()
      : editingIndex !== null
        ? rows[editingIndex] ?? null
        : null;

  const showGeneral = section === "all" || section === "general";
  const showEntries = section === "all" || section === "entries";

  return (
    <div className={section === "all" ? "page-body" : "settings-section-body"}>
      {section === "all" ? (
        <div className="page-head">
          <h2>设置</h2>
          {message && <div className={`msg inline-msg ${message.kind}`}>{message.text}</div>}
        </div>
      ) : (
        message && <div className={`msg inline-msg settings-section-msg ${message.kind}`}>{message.text}</div>
      )}

      {showGeneral && (
      <section className="card">
        <div className="card-head-row">
          <div className="card-title">全局默认</div>
          <button
            className="primary"
            disabled={saving || !globalDirty}
            onClick={() => void handleSaveGlobal()}
          >
            {saving ? "保存中…" : "保存全局设置"}
          </button>
        </div>
        <div className="global-setting-list">
          <div className="global-setting-row">
            <div className="global-setting-meta">
              <div className="global-setting-label">监听地址（仅回环）</div>
              <div className="hint">仅允许绑定本地回环地址，Codex 需配置同一端口。</div>
            </div>
            <input
              className="global-setting-input wide"
              aria-label="监听地址（仅回环）"
              value={effectiveGlobal.listen}
              onChange={(e) => patchGlobal({ listen: e.target.value })}
            />
          </div>
          <div className="global-setting-row">
            <div className="global-setting-meta">
              <div className="global-setting-label">运行时请求体图片瘦身阈值（MB，base64 口径，0=禁用）</div>
              <div className="hint">推荐 15 MB；仅在发包总大小超限时临时替换工具大图（不改本地历史文件）。</div>
            </div>
            <input
              className="global-setting-input narrow"
              aria-label="运行时请求体图片瘦身阈值"
              type="number"
              min={0}
              value={effectiveGlobal.image_slim_threshold_mb ?? 15}
              onChange={(e) =>
                patchGlobal({ image_slim_threshold_mb: Math.max(0, Number(e.target.value) || 0) })
              }
            />
          </div>
          <div className="global-setting-row">
            <div className="global-setting-meta">
              <div className="global-setting-label">运行时保留最近图片数</div>
              <div className="hint">仅作用于运行时代理瘦身（离线图片瘦身固定按单条 &gt; 64 KB 且默认保留最近 5 张）。</div>
            </div>
            <input
              className="global-setting-input narrow"
              aria-label="运行时保留最近图片数"
              type="number"
              min={0}
              value={effectiveGlobal.image_slim_keep_recent ?? 5}
              onChange={(e) =>
                patchGlobal({ image_slim_keep_recent: Math.max(0, Number(e.target.value) || 0) })
              }
            />
          </div>
          <div className="global-setting-row">
            <div className="global-setting-meta">
              <div className="global-setting-label">孤儿来源标注</div>
              <div className="hint">改写孤儿工具输出时在正文前附加来源说明头。</div>
            </div>
            <label className="inline-check global-setting-check">
              <input
                type="checkbox"
                aria-label="孤儿来源标注"
                checked={effectiveGlobal.orphan_header}
                onChange={(e) => patchGlobal({ orphan_header: e.target.checked })}
              />
              <span>启用</span>
            </label>
          </div>
        </div>
      </section>
      )}

      {showEntries && (
      <>
      <div className="routes-head">
        <h3>上游入口（{rows.length}）</h3>
        <div className="routes-actions">
          <button
            title="导出全部入口定义（自动排除 API Key）"
            onClick={async () => {
              try {
                const contents = exportRoutesPayload(rows);
                const path = await invoke<string | null>("export_routes_file", { contents });
                setMessage({ kind: "ok", text: path ? `已导出到：${path}（不含 API Key）` : "已取消导出" });
              } catch (e) {
                setMessage({ kind: "err", text: `导出失败：${e}` });
              }
            }}
          >
            导出
          </button>
          <button
            title="从 JSON 文件导入入口（自动剥离密钥字段）"
            onClick={() => {
              const input = document.createElement("input");
              input.type = "file";
              input.accept = ".json,application/json";
              input.onchange = async () => {
                const file = input.files?.[0];
                if (!file) return;
                try {
                  const incoming = parseRoutesImport(await file.text());
                  const mergedConfig = toConfig(rows, base);
                  const nextEntries = { ...(mergedConfig.entries ?? {}), ...incoming };
                  const mergedRows = toEntryRows({ ...mergedConfig, entries: nextEntries });
                  const count = Object.keys(incoming).length;
                  await onPersistConfig(mergedRows, base, `已导入并保存 ${count} 条入口`);
                } catch (e) {
                  setMessage({ kind: "err", text: `导入失败：${e}` });
                }
              };
              input.click();
            }}
          >
            导入
          </button>
          <button className="primary" onClick={() => setEditingIndex("new")}>
            + 添加入口
          </button>
        </div>
      </div>

      {rows.length === 0 && (
        <div className="card hint">
          还没有上游入口。点击右上角「+ 添加入口」，选择预设并填入 API Key 即可一键拉取模型。
        </div>
      )}

      <div className="entry-card-list">
        {displayRows.map((row, i) => {
          const keyTrimmed = row.key.trim();
          const keyStatus = keyTrimmed ? keyStatuses[keyTrimmed] : undefined;
          const effPreset = inferEffectivePreset(row.preset, row.upstream);
          const presetInfo = PRESET_META[effPreset];
          const modelCount = row.models.filter((m) => m.id.trim()).length;
          const isDragging = dragState?.from === i;
          const dropBefore =
            dragState !== null &&
            dragState.slot === i &&
            dragState.slot !== dragState.from &&
            dragState.slot !== dragState.from + 1;
          const dropAfter =
            dragState !== null &&
            i === displayRows.length - 1 &&
            dragState.slot === displayRows.length &&
            dragState.from !== displayRows.length - 1;
          const cardClasses = [
            "card",
            "entry-card",
            row.enabled ? "" : "entry-disabled",
            isDragging ? "entry-dragging" : "",
            dropBefore ? "drop-before" : "",
            dropAfter ? "drop-after" : "",
          ]
            .filter(Boolean)
            .join(" ");
          return (
            <div
              className={cardClasses}
              key={keyTrimmed || `new-${i}`}
              ref={(el) => {
                cardRefs.current[i] = el;
              }}
            >
              <div className="entry-card-top">
                <div className="entry-card-identity">
                  <button
                    type="button"
                    className={`drag-handle${isDragging ? " grabbing" : ""}`}
                    aria-label="拖动调整顺序（也可用方向键）"
                    title="拖动调整顺序"
                    disabled={saving || displayRows.length < 2}
                    onPointerDown={(e) => {
                      if (e.button !== 0 || saving || displayRows.length < 2) return;
                      e.preventDefault();
                      e.currentTarget.setPointerCapture(e.pointerId);
                      setDragState({ from: i, slot: i });
                    }}
                    onPointerMove={(e) => {
                      if (!dragState) return;
                      const slot = computeDropSlot(e.clientY);
                      if (slot !== dragState.slot) {
                        setDragState({ from: dragState.from, slot });
                      }
                    }}
                    onPointerUp={(e) => finishDrag(e, true)}
                    onPointerCancel={(e) => finishDrag(e, false)}
                    onKeyDown={(e) => {
                      if (e.key === "ArrowUp" && i > 0) {
                        e.preventDefault();
                        void commitReorder(i, i - 1);
                      } else if (e.key === "ArrowDown" && i < displayRows.length - 1) {
                        e.preventDefault();
                        void commitReorder(i, i + 1);
                      }
                    }}
                  >
                    <svg
                      width="14"
                      height="14"
                      viewBox="0 0 16 16"
                      fill="currentColor"
                      aria-hidden="true"
                    >
                      <circle cx="5.5" cy="3.5" r="1.2" />
                      <circle cx="10.5" cy="3.5" r="1.2" />
                      <circle cx="5.5" cy="8" r="1.2" />
                      <circle cx="10.5" cy="8" r="1.2" />
                      <circle cx="5.5" cy="12.5" r="1.2" />
                      <circle cx="10.5" cy="12.5" r="1.2" />
                    </svg>
                  </button>
                  <span className={`pill ${presetInfo.badgeClass}`}>{presetInfo.label}</span>
                  <strong className="entry-card-title">{row.display_name || keyTrimmed}</strong>
                  <code className="entry-key-badge">{keyTrimmed}</code>
                  {!row.enabled && <span className="pill pill-muted">已停用</span>}
                </div>
                <div className="entry-card-actions">
                  <label className="inline-check compact-toggle">
                    <input
                      type="checkbox"
                      checked={row.enabled}
                      disabled={saving}
                      onChange={() => void handleToggleEnabled(i)}
                    />
                    <span>启用</span>
                  </label>
                  <button onClick={() => setEditingIndex(i)}>编辑</button>
                  <button onClick={() => onEditUsage(i)}>用量查询</button>
                  <button
                    className="danger-outline"
                    disabled={saving}
                    title="删除此入口（其 key 将退役禁止复用）"
                    onClick={() => void handleRemoveEntry(i)}
                  >
                    删除
                  </button>
                </div>
              </div>

              <div className="entry-card-meta">
                <span className="entry-upstream">{row.upstream}</span>
                {keyStatus?.configured ? (
                  <span className="pill pill-ok">Key {keyStatus.mask ?? "***"}</span>
                ) : (
                  <span className="pill pill-warn">未配 Key</span>
                )}
                <span className="pill pill-muted">{modelCount} 个模型</span>
                <span className="hint">用量：{balanceSummary(row.balance)}</span>
                {keyTrimmed && (
                  <span
                    className="entry-prefix"
                    title="该入口暴露给 Codex 的模型 ID 前缀，用于精准区分提供商与 API Key"
                  >
                    前缀 <code>hcy-{keyTrimmed}/</code>
                  </span>
                )}
              </div>

              {modelCount > 0 ? (
                <div className="entry-model-chips">
                  {row.models
                    .filter((m) => m.id.trim())
                    .slice(0, 6)
                    .map((m) => (
                      <code className="model-chip" key={m.id}>
                        hcy-{keyTrimmed}/{m.id}
                      </code>
                    ))}
                  {modelCount > 6 && <span className="hint">+{modelCount - 6}</span>}
                </div>
              ) : (
                <div className="entry-empty-hint hint">尚未配置模型，点击「编辑」可一键拉取。</div>
              )}
            </div>
          );
        })}
      </div>
      </>
      )}

      {showGeneral && (
      <>
      <section className="card runtime-card">
        <div className="card-title">Codex 接入参数 &amp; 聚合预览</div>
        <div className="codex-params-box">
          <div className="codex-param-row">
            <span className="codex-param-label">名称</span>
            <code className="codex-param-value">Codex Switch</code>
            <CopyIconButton value="Codex Switch" ariaLabel="复制名称" />
          </div>
          <div className="codex-param-row">
            <span className="codex-param-label">基础 URL</span>
            <code className="codex-param-value">{codexBaseUrl}</code>
            <CopyIconButton value={codexBaseUrl} ariaLabel="复制基础 URL" />
          </div>
          <div className="codex-param-row">
            <span className="codex-param-label">身份验证</span>
            <div className="codex-param-auth">
              <strong>无</strong>
              <span className="hint">各入口真实 API Key 由 Codex Switch 本地受控托管，转发时自动注入并剥离入站凭据</span>
            </div>
          </div>
        </div>
        <ol className="codex-steps hint">
          <li>在 Codex「设置 → 模型提供商与网关 → 添加」按上方参数填写保存（Provider ID 保持 <code>halcyon</code>）；</li>
          <li>在 Codex 中自行切换 <code>OpenAI</code> 与 <code>Codex Switch</code>（不改写你的 <code>config.toml</code>）；</li>
          <li>在 Codex Switch 增删入口或模型并保存后，重启 Codex 桌面版刷新。</li>
        </ol>
        <div className="codex-preview-head">
          <span className="hint">聚合模型清单（同名模型靠显示名区分）</span>
          <div className="codex-preview-actions">
            <button disabled={syncBusy} onClick={onRefreshAggregated}>
              刷新预览
            </button>
            <button
              className="secondary-subtle"
              disabled={syncBusy}
              title="仅导出 halcyon-model-catalog.json，不改动 config.toml"
              onClick={() => void handleGenerateCatalogOnly()}
            >
              仅生成模型目录文件
            </button>
          </div>
        </div>
        {aggregatedModels.length === 0 ? (
          <p className="hint">暂无启用模型。点击上方入口的「编辑」拉取或添加模型后显示。</p>
        ) : (
          <div className="agg-list">
            {aggregatedModels.map((m) => (
              <div className="agg-row" key={m.id}>
                <code className="agg-id">{m.id}</code>
                <span className="agg-label">{m.display_name}</span>
                <span className="hint">
                  {m.preset} · {m.context_window}
                </span>
              </div>
            ))}
          </div>
        )}
        {syncMsg && <div className={`msg ${syncMsg.kind}`}>{syncMsg.text}</div>}
        {multiAgentNote && <p className="hint">{multiAgentNote}</p>}
      </section>

      {(base.retired_entry_keys?.length ?? 0) > 0 && (
        <section className="card runtime-card">
          <div className="card-title">已退役入口 key（永久禁止复用）</div>
          <div className="hint">{base.retired_entry_keys?.join("、")}</div>
        </section>
      )}

      <section className="card runtime-card">
        <div className="card-title">运行环境</div>
        {runtimeError !== null ? (
          <div className="msg err">无法读取运行环境：{runtimeError}</div>
        ) : runtimeInfo ? (
          <>
            <div className="runtime-row">
              <span className="runtime-label">运行形态</span>
              <span className="runtime-value">{runtimeInfo.mode === "portable" ? "便携版" : "安装版"}</span>
            </div>
            <div className="runtime-row">
              <span className="runtime-label">数据目录</span>
              <span className="runtime-path">{runtimeInfo.data_dir || "-"}</span>
            </div>
            <div className="runtime-row">
              <span className="runtime-label">配置文件</span>
              <span className="runtime-path">{runtimeInfo.config_path || "-"}</span>
            </div>
            {runtimeInfo.mode === "portable" && (
              <p className="hint">data\ 文件夹是便携模式标记，请勿删除——删除后会切换到安装版数据目录。</p>
            )}
          </>
        ) : (
          <div className="hint">读取中…</div>
        )}
      </section>
      </>
      )}

      {editingRow && (
        <EntryEditorModal
          initial={editingRow}
          existingKeys={rows.map((r) => r.key.trim()).filter(Boolean)}
          retiredKeys={base.retired_entry_keys ?? []}
          keyStatus={editingRow.key.trim() ? keyStatuses[editingRow.key.trim()] : undefined}
          onRefreshKeys={onRefreshKeys}
          onSave={handleSaveModal}
          onClose={() => setEditingIndex(null)}
        />
      )}
    </div>
  );
}
