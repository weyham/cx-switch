import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  inferEffectivePreset,
  mergeSelectedModels,
  PRESET_META,
  type ApiKeyStatus,
  type EntryRow,
  type FetchedModel,
  type FetchModelsResult,
  type ImageMultiToolMode,
  type Preset,
} from "../types";
import FetchedModelPickerModal from "./FetchedModelPickerModal";

const PRESET_OPTIONS: Array<{ value: Preset | ""; label: string }> = [
  { value: "", label: "自动识别" },
  { value: "deepseek", label: "DeepSeek" },
  { value: "kimi", label: "Kimi" },
  { value: "glm", label: "GLM" },
  { value: "generic", label: "通用" },
];

export default function EntryEditorModal({
  initial,
  existingKeys,
  retiredKeys,
  keyStatus,
  onRefreshKeys,
  onSave,
  onClose,
}: {
  initial: EntryRow;
  existingKeys: string[];
  retiredKeys: string[];
  keyStatus?: ApiKeyStatus;
  onRefreshKeys: () => void;
  onSave: (row: EntryRow, pendingApiKey: string) => Promise<string | null>;
  onClose: () => void;
}) {
  const [draft, setDraft] = useState<EntryRow>(() => ({
    ...initial,
    models: initial.models.map((m) => ({ ...m })),
  }));
  const [apiKeyDraft, setApiKeyDraft] = useState("");
  const [keyBusy, setKeyBusy] = useState(false);
  const [keyMsg, setKeyMsg] = useState<{ kind: "ok" | "err"; text: string } | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // 拉取模型列表状态
  const [fetching, setFetching] = useState(false);
  const [fetchError, setFetchError] = useState<string | null>(null);
  const [fetchedModels, setFetchedModels] = useState<FetchedModel[] | null>(null);
  const [fetchedUrl, setFetchedUrl] = useState<string | null>(null);
  const [pickerOpen, setPickerOpen] = useState(false);

  const keyTrimmed = draft.key.trim();
  const effectivePreset = inferEffectivePreset(draft.preset, draft.upstream);
  const presetInfo = PRESET_META[effectivePreset];

  const patch = (partial: Partial<EntryRow>) => setDraft((d) => ({ ...d, ...partial }));

  const selectPreset = (next: Preset | "") => {
    setDraft((d) => {
      const updated: EntryRow = { ...d, preset: next };
      if (d.isNew && next) {
        const meta = PRESET_META[next];
        if (!d.upstream.trim() && meta.defaultUpstream) updated.upstream = meta.defaultUpstream;
        if (!d.display_name.trim() && meta.defaultDisplayName) updated.display_name = meta.defaultDisplayName;
      }
      return updated;
    });
  };

  const handleSaveKeyNow = async () => {
    const secret = apiKeyDraft.trim();
    if (!keyTrimmed || !secret || draft.isNew) return;
    setKeyBusy(true);
    setKeyMsg(null);
    try {
      await invoke("set_entry_api_key", { key: keyTrimmed, apiKey: secret });
      setApiKeyDraft("");
      setKeyMsg({ kind: "ok", text: "API Key 已受控保存（不回显明文）" });
      onRefreshKeys();
    } catch (e) {
      setKeyMsg({ kind: "err", text: `保存 Key 失败：${e}` });
    } finally {
      setKeyBusy(false);
    }
  };

  const handleClearKey = async () => {
    if (!keyTrimmed || draft.isNew) return;
    setKeyBusy(true);
    setKeyMsg(null);
    try {
      await invoke("clear_entry_api_key", { key: keyTrimmed });
      setKeyMsg({ kind: "ok", text: "API Key 已清除" });
      onRefreshKeys();
    } catch (e) {
      setKeyMsg({ kind: "err", text: `清除 Key 失败：${e}` });
    } finally {
      setKeyBusy(false);
    }
  };

  const runFetchModels = async () => {
    const upstream = draft.upstream.trim();
    if (!upstream) {
      setFetchError("请先填写上游地址");
      return;
    }
    setFetching(true);
    setFetchError(null);
    try {
      const res = await invoke<FetchModelsResult>("fetch_entry_models", {
        entryKey: keyTrimmed,
        upstream,
        apiKey: apiKeyDraft.trim() || null,
      });
      setFetchedModels(res.models);
      setFetchedUrl(res.url_used);
      setPickerOpen(true);
    } catch (e) {
      setFetchError(`${e}`);
    } finally {
      setFetching(false);
    }
  };

  const handleSubmit = async () => {
    setError(null);
    if (!keyTrimmed) {
      setError("入口 key 不能为空");
      return;
    }
    if (!/^[A-Za-z0-9_-]+$/.test(keyTrimmed)) {
      setError("入口 key 仅支持英文字母、数字、- 和 _");
      return;
    }
    if (draft.isNew && existingKeys.includes(keyTrimmed)) {
      setError(`入口 key "${keyTrimmed}" 已存在`);
      return;
    }
    if (draft.isNew && retiredKeys.includes(keyTrimmed)) {
      setError(`入口 key "${keyTrimmed}" 已退役，禁止复用`);
      return;
    }
    const upstream = draft.upstream.trim();
    if (!/^https?:\/\//.test(upstream)) {
      setError("上游地址必须以 http:// 或 https:// 开头");
      return;
    }
    setSaving(true);
    try {
      const errMsg = await onSave(draft, apiKeyDraft.trim());
      if (errMsg) {
        setError(errMsg);
        return;
      }
      setApiKeyDraft("");
      onClose();
    } finally {
      setSaving(false);
    }
  };

  const modelPrefix = `hcy-${keyTrimmed || "<key>"}/`;

  return (
    <>
      <div className="modal-overlay" role="dialog" aria-modal="true" aria-label={draft.isNew ? "添加上游入口" : "编辑上游入口"}>
        <div className="modal entry-editor-modal">
          <div className="page-head">
            <div>
              <h2>{draft.isNew ? "添加上游入口" : `编辑上游入口：${draft.display_name || keyTrimmed}`}</h2>
              <div className="hint">配置保存到 config.json，API Key 独立受控托管于 secrets.json。</div>
            </div>
            <button onClick={onClose}>关闭</button>
          </div>

          <div className="preset-bar">
            <span className="hint preset-bar-label">预设</span>
            <div className="preset-chips">
              {PRESET_OPTIONS.map((opt) => (
                <button
                  key={opt.value || "auto"}
                  type="button"
                  className={`preset-chip ${draft.preset === opt.value ? "active" : ""}`}
                  onClick={() => selectPreset(opt.value)}
                >
                  {opt.label}
                </button>
              ))}
            </div>
            <span className={`pill ${presetInfo.badgeClass} preset-effective`}>
              当前生效：{presetInfo.label}
            </span>
          </div>

          <section className="editor-section">
            <div className="editor-section-head">
              <h3>基本信息</h3>
              <label className="inline-check">
                <input
                  type="checkbox"
                  checked={draft.enabled}
                  onChange={(e) => patch({ enabled: e.target.checked })}
                />
                <span>启用该入口</span>
              </label>
            </div>
            <div className="editor-grid-2">
              <label>
                入口 key（保存后锁定）
                <input
                  value={draft.key}
                  disabled={!draft.isNew}
                  placeholder="例如 kimi1"
                  onChange={(e) => patch({ key: e.target.value })}
                />
              </label>
              <label>
                显示名
                <input
                  value={draft.display_name}
                  placeholder={presetInfo.defaultDisplayName || "例如 Kimi 1"}
                  onChange={(e) => patch({ display_name: e.target.value })}
                />
              </label>
              <label className="grid-span-2">
                上游地址
                <input
                  value={draft.upstream}
                  placeholder="https://api.kimi.com/coding/v1"
                  onChange={(e) => patch({ upstream: e.target.value })}
                />
              </label>
            </div>
          </section>

          <section className="editor-section">
            <div className="editor-section-head">
              <h3>API Key</h3>
              {keyStatus?.configured ? (
                <span className="pill pill-ok">
                  已配置 {keyStatus.mask ?? "***"}（{keyStatus.storage}）
                </span>
              ) : (
                <span className="pill pill-warn">未配置</span>
              )}
            </div>
            <div className="editor-key-row">
              <input
                type="password"
                className="grow"
                value={apiKeyDraft}
                disabled={keyBusy}
                placeholder={
                  draft.isNew
                    ? "输入 API Key，点底部「保存」时将先保存入口再受控写入"
                    : keyStatus?.configured
                      ? "输入新 API Key 可覆盖当前已托管密钥"
                      : "输入 API Key 后点「保存 Key」或直接点底部「保存」"
                }
                onChange={(e) => setApiKeyDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !draft.isNew && apiKeyDraft.trim() && !keyBusy) {
                    e.preventDefault();
                    void handleSaveKeyNow();
                  }
                }}
              />
              {!draft.isNew && (
                <button disabled={keyBusy || !apiKeyDraft.trim()} onClick={handleSaveKeyNow}>
                  {keyBusy ? "保存中…" : "保存 Key"}
                </button>
              )}
              {!draft.isNew && keyStatus?.configured && (
                <button className="danger-outline" disabled={keyBusy} onClick={handleClearKey}>
                  清除
                </button>
              )}
            </div>
            {keyMsg && <div className={`msg ${keyMsg.kind}`}>{keyMsg.text}</div>}
          </section>

          <section className="editor-section">
            <div className="editor-section-head">
              <div className="editor-title-inline">
                <h3>模型列表</h3>
                <span className="hint">
                  暴露为 <code>{modelPrefix}&lt;模型ID&gt;</code>
                </span>
              </div>
              <div className="routes-actions">
                <button
                  disabled={fetching}
                  onClick={() => {
                    if (fetchedModels && fetchedModels.length > 0) {
                      setPickerOpen(true);
                    } else {
                      void runFetchModels();
                    }
                  }}
                >
                  {fetching
                    ? "拉取中…"
                    : fetchedModels && fetchedModels.length > 0
                      ? `选择模型 (${fetchedModels.length})`
                      : "拉取模型列表"}
                </button>
                <button
                  onClick={() =>
                    patch({
                      models: [...draft.models, { id: "", display_name: "", context_window: null }],
                    })
                  }
                >
                  + 手动添加
                </button>
              </div>
            </div>
            {fetchError && <div className="msg err">{fetchError}</div>}
            {draft.models.length === 0 ? (
              <div className="empty-inline hint">尚未登记模型。填入 API Key 后可点击「拉取模型列表」批量勾选，或手动添加。</div>
            ) : (
              <div className="model-table">
                {draft.models.map((m, mi) => (
                  <div className="model-grid-row" key={mi}>
                    <input
                      value={m.id}
                      placeholder="真实模型 ID，如 kimi-k3"
                      onChange={(e) => {
                        const next = draft.models.map((item, j) =>
                          j === mi ? { ...item, id: e.target.value } : item,
                        );
                        patch({ models: next });
                      }}
                    />
                    <input
                      value={m.display_name ?? ""}
                      placeholder={`显示名（默认 ${m.id || "模型"}（${draft.display_name || keyTrimmed || "入口"}））`}
                      onChange={(e) => {
                        const next = draft.models.map((item, j) =>
                          j === mi ? { ...item, display_name: e.target.value } : item,
                        );
                        patch({ models: next });
                      }}
                    />
                    <input
                      type="number"
                      min={0}
                      value={m.context_window ?? ""}
                      placeholder="默认 1000000"
                      title="可选 context_window（默认 1000000，即 1M）"
                      onChange={(e) => {
                        const val = e.target.value.trim();
                        const next = draft.models.map((item, j) =>
                          j === mi ? { ...item, context_window: val ? Number(val) : null } : item,
                        );
                        patch({ models: next });
                      }}
                    />
                    <button
                      className="link-btn"
                      onClick={() => patch({ models: draft.models.filter((_, j) => j !== mi) })}
                    >
                      移除
                    </button>
                  </div>
                ))}
              </div>
            )}
          </section>

          <details className="compat-disclosure">
            <summary>高级兼容选项（默认继承预设 {presetInfo.label}）</summary>
            <div className="editor-grid-3 compat-grid">
              <label>
                web_search
                <select value={draft.web_search} onChange={(e) => patch({ web_search: e.target.value })}>
                  <option value="note">note</option>
                  <option value="drop">drop</option>
                  <option value="normalize">normalize</option>
                </select>
              </label>
              <label>
                note 上限
                <input
                  type="number"
                  min={0}
                  placeholder="默认 20"
                  value={draft.web_search_note_max}
                  onChange={(e) => patch({ web_search_note_max: e.target.value })}
                />
              </label>
              <label>
                多图工具策略
                <select
                  value={draft.multi_image_tool_mode}
                  onChange={(e) => patch({ multi_image_tool_mode: e.target.value as ImageMultiToolMode | "" })}
                >
                  <option value="">随预设</option>
                  <option value="textify_all">全部纯文本化</option>
                  <option value="keep_latest">保留最新 1 张</option>
                  <option value="passthrough">原样透传</option>
                </select>
              </label>
              <label>
                运行时请求体图片瘦身阈值（MB，0=禁用）
                <input
                  type="number"
                  min={0}
                  placeholder="继承全局（默认 15）"
                  value={draft.image_slim_threshold_mb}
                  onChange={(e) => patch({ image_slim_threshold_mb: e.target.value })}
                />
              </label>
              <label>
                保留最近图片
                <input
                  type="number"
                  min={0}
                  placeholder="继承全局"
                  value={draft.image_slim_keep_recent}
                  onChange={(e) => patch({ image_slim_keep_recent: e.target.value })}
                />
              </label>
              <div className="field-align-bottom">
                <label className="inline-check">
                  <input
                    type="checkbox"
                    checked={draft.strip_encrypted_reasoning}
                    onChange={(e) => patch({ strip_encrypted_reasoning: e.target.checked })}
                  />
                  <span>剥离 opaque 加密推理</span>
                </label>
              </div>
            </div>
          </details>

          {error && <div className="msg err">{error}</div>}

          <div className="modal-footer">
            <span className="hint mono">模型前缀：{modelPrefix}</span>
            <div className="modal-footer-actions">
              <button disabled={saving} onClick={onClose}>
                取消
              </button>
              <button className="primary" disabled={saving} onClick={handleSubmit}>
                {saving ? "保存中…" : "保存"}
              </button>
            </div>
          </div>
        </div>
      </div>

      {pickerOpen && fetchedModels && (
        <FetchedModelPickerModal
          fetched={fetchedModels}
          urlUsed={fetchedUrl}
          existingIds={draft.models.map((m) => m.id)}
          loading={fetching}
          onRefresh={() => void runFetchModels()}
          onApply={(ids) => {
            patch({ models: mergeSelectedModels(draft.models, ids) });
            setPickerOpen(false);
          }}
          onClose={() => setPickerOpen(false)}
        />
      )}
    </>
  );
}
