import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  effectiveEntryKeys,
  inferEffectivePreset,
  KEY_POOL_POLICY_TEXT,
  nextKeyPoolId,
  type EntryKeyMeta,
  mergeSelectedModels,
  PRESET_META,
  type ApiKeyStatus,
  type EntryRow,
  type FetchedModel,
  type PoolKeyStatus,
  type FetchModelsResult,
  type ImageMultiToolMode,
  type Preset,
} from "../types";
import FetchedModelPickerModal from "./FetchedModelPickerModal";
import ReasoningLevelsEditor from "./ReasoningLevelsEditor";
import { getFocusableElements, useModalFocusTrap } from "../focusTrap";
import type { FocusTargetLike } from "../focusRestore";
import { normalizeModelReasoning, REASONING_LEVELS, unknownReasoningLevels } from "../reasoning";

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
    keys: initial.keys ? initial.keys.map((k) => ({ ...k })) : undefined,
  }));
  const [keyDrafts, setKeyDrafts] = useState<Record<string, string>>({});
  const [poolStatuses, setPoolStatuses] = useState<Record<string, { configured: boolean; masked: string | null }>>({});
  const usedKeyIdsRef = useRef<Set<string>>(new Set(effectiveEntryKeys(initial.keys).map((k) => k.id)));
  const poolStatusSeqRef = useRef(0);
  const [keyBusy, setKeyBusy] = useState(false);
  const [keyMsg, setKeyMsg] = useState<{ kind: "ok" | "err"; text: string } | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const trapContainerRef = useModalFocusTrap(onClose);
  const fetchModelsBtnRef = useRef<HTMLButtonElement>(null);

  // 拉取模型列表状态
  const [fetching, setFetching] = useState(false);
  const [fetchError, setFetchError] = useState<string | null>(null);
  const [fetchedModels, setFetchedModels] = useState<FetchedModel[] | null>(null);
  const [fetchedUrl, setFetchedUrl] = useState<string | null>(null);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [metadataAvailable, setMetadataAvailable] = useState<boolean | undefined>(undefined);
  const [metadataEnriched, setMetadataEnriched] = useState<boolean | undefined>(undefined);

  const keyTrimmed = draft.key.trim();
  const effectivePreset = inferEffectivePreset(draft.preset, draft.upstream);
  const presetInfo = PRESET_META[effectivePreset];

  const patch = (partial: Partial<EntryRow>) => setDraft((d) => ({ ...d, ...partial }));

  const patchModel = (index: number, partial: Partial<(typeof draft.models)[number]>) => {
    setDraft((current) => ({
      ...current,
      models: current.models.map((model, i) => (i === index ? { ...model, ...partial } : model)),
    }));
  };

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

  const poolList = effectiveEntryKeys(draft.keys);

  const refreshPoolStatuses = async (entryKey: string) => {
    const trimmed = entryKey.trim();
    if (!trimmed) return;
    const seq = ++poolStatusSeqRef.current;
    try {
      const raw = await invoke<PoolKeyStatus[] | { statuses: PoolKeyStatus[] }>("get_entry_key_statuses", { entryKey: trimmed });
      const list = Array.isArray(raw) ? raw : (raw.statuses ?? []);
      const map: Record<string, { configured: boolean; masked: string | null }> = {};
      for (const item of list) {
        map[item.keyId] = { configured: Boolean(item.configured), masked: item.masked ?? null };
      }
      if (seq !== poolStatusSeqRef.current) return;
      setPoolStatuses(map);
    } catch {
      /* 后端命令尚未合入时保留默认 Key 旧状态展示 */
    }
  };

  useEffect(() => {
    if (!initial.isNew && initial.key.trim()) void refreshPoolStatuses(initial.key.trim());
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const statusOfPoolKey = (item: EntryKeyMeta) => {
    const st = poolStatuses[item.id];
    if (st) return st;
    if (item.id === 'default' && keyStatus) {
      return { configured: Boolean(keyStatus.configured), masked: keyStatus.mask };
    }
    return { configured: false, masked: null };
  };

  const patchPoolMeta = (keyId: string, partial: Partial<EntryKeyMeta>) => {
    setDraft((d) => ({
      ...d,
      keys: effectiveEntryKeys(d.keys).map((k) =>
        k.id === keyId ? { ...k, ...partial } : { ...k },
      ),
    }));
  };

  const addPoolKey = () => {
    const id = nextKeyPoolId(usedKeyIdsRef.current);
    usedKeyIdsRef.current.add(id);
    const maxPriority = poolList.reduce((m, k) => Math.max(m, k.priority), 0);
    const item: EntryKeyMeta = {
      id,
      label: `Key ${poolList.length + 1}`,
      enabled: true,
      priority: poolList.length === 0 ? 0 : maxPriority + 1,
    };
    patch({ keys: [...poolList.map((k) => ({ ...k })), item] });
  };

  const setPoolSecret = async (item: EntryKeyMeta) => {
    if (draft.isNew || !keyTrimmed) {
      setKeyMsg({ kind: "err", text: "请先保存入口（底部「保存」）后再设置 API Key，避免产生孤立 secrets" });
      return;
    }
    const secret = (keyDrafts[item.id] ?? "").trim();
    if (!secret) {
      setKeyMsg({ kind: "err", text: `请先输入「${item.label}」的 API Key` });
      return;
    }
    if (keyBusy) return;
    setKeyBusy(true);
    setKeyMsg(null);
    try {
      await invoke("set_entry_api_key", { entryKey: keyTrimmed, keyId: item.id, apiKey: secret });
      setKeyDrafts((prev) => {
        const next = { ...prev };
        delete next[item.id];
        return next;
      });
      await refreshPoolStatuses(keyTrimmed);
      onRefreshKeys();
      setKeyMsg({ kind: "ok", text: `已受控保存「${item.label}」的 API Key（不回显明文）` });
    } catch (e) {
      setKeyMsg({ kind: "err", text: `保存 Key「${item.label}」失败：${e}` });
    } finally {
      setKeyBusy(false);
    }
  };

  const removePoolKey = async (item: EntryKeyMeta) => {
    const entryKey = draft.key.trim();
    if (draft.isNew || !entryKey) {
      patch({ keys: poolList.filter((k) => k.id !== item.id).map((k) => ({ ...k })) });
      setKeyMsg({ kind: "ok", text: "已移除未保存的本地 Key 行（未调用密钥接口）" });
      return;
    }
    if (keyBusy) return;
    setKeyBusy(true);
    setKeyMsg(null);
    try {
      await invoke("delete_entry_api_key", { entryKey, keyId: item.id });
      setDraft((d) => ({
        ...d,
        keys: effectiveEntryKeys(d.keys)
          .filter((k) => k.id !== item.id)
          .map((k) => ({ ...k })),
      }));
      setKeyDrafts((prev) => {
        const next = { ...prev };
        delete next[item.id];
        return next;
      });
      await refreshPoolStatuses(entryKey);
      onRefreshKeys();
      setKeyMsg({ kind: "ok", text: `已删除「${item.label}」的密钥，点击底部「保存」同步 Key 池元数据` });
    } catch (e) {
      setKeyMsg({ kind: "err", text: `删除 Key「${item.label}」失败：${e}，元数据行已保留` });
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
        apiKey: keyDrafts.default?.trim() || null,
      });
      setFetchedModels(res.models);
      setFetchedUrl(res.url_used);
      setMetadataAvailable(res.metadataAvailable);
      setMetadataEnriched(res.metadataEnriched);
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
    for (const model of draft.models) {
      const unknown = unknownReasoningLevels(model.supported_reasoning_levels);
      if (unknown.length > 0) {
        setError(`模型 ${model.id || "未命名"} 包含不支持的推理档位：${unknown.join(", ")}`);
        return;
      }
      const explicitDefault = model.default_reasoning_level?.trim().toLowerCase() || "";
      if (explicitDefault && (!REASONING_LEVELS.includes(explicitDefault as (typeof REASONING_LEVELS)[number]))) {
        setError(`模型 ${model.id || "未命名"} 的默认档位无效：${explicitDefault}`);
        return;
      }
    }
    setSaving(true);
    try {
      const payload: EntryRow = {
        ...draft,
        models: draft.models.map((model) => ({
          ...model,
          ...normalizeModelReasoning(model.supported_reasoning_levels, model.default_reasoning_level),
        })),
      };
      const errMsg = await onSave(payload, "");
      if (errMsg) {
        setError(errMsg);
        return;
      }
      if (draft.isNew) {
        const savedKey = keyTrimmed;
        setDraft((d) => ({ ...d, key: savedKey, isNew: false }));
        setKeyMsg({ kind: "ok", text: `入口「${savedKey}」已保存，现在可设置或添加池内 Key` });
        onRefreshKeys();
        await refreshPoolStatuses(savedKey);
      } else {
        onClose();
      }
    } finally {
      setSaving(false);
    }
  };

  const pickerReturnFocusFallback = (): FocusTargetLike | null => {
    const btn = fetchModelsBtnRef.current;
    if (btn && !btn.disabled) return btn;
    return getFocusableElements(trapContainerRef.current)[0] ?? trapContainerRef.current;
  };

  const modelPrefix = `hcy-${keyTrimmed || "<key>"}/`;

  return (
    <>
      <div className="modal-overlay" role="dialog" aria-modal="true" aria-label={draft.isNew ? "添加上游入口" : "编辑上游入口"}>
        <div className="modal entry-editor-modal" ref={trapContainerRef} tabIndex={-1}>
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

          <section className="editor-section" aria-label="API Key 池">
            <div className="editor-section-head">
              <h3>API Key 池</h3>
              <div className="routes-actions">
                {poolList.length === 0 && (
                  <button type="button" onClick={() => patch({ keys: undefined })}>恢复默认 Key</button>
                )}
                <button type="button" onClick={addPoolKey}>+ 添加 Key</button>
              </div>
            </div>
            <p className="hint">{KEY_POOL_POLICY_TEXT}</p>
            {draft.isNew && (
              <div className="msg status-queue" role="note">
                新入口需先点击底部「保存」写入入口配置，之后才能设置或删除密钥；未保存前不会调用任何密钥接口（可先编辑备注、优先级和启停元数据）。
              </div>
            )}
            {poolList.length === 0 ? (
              <p className="hint">Key 池暂无行。点击「+ 添加 Key」新增，或点击「恢复默认 Key」。</p>
            ) : (
              <div className="key-pool-list">
                {poolList.map((item) => {
                  const st = statusOfPoolKey(item);
                  const configured = st.configured;
                  return (
                    <div className="key-pool-row" key={item.id} data-key-id={item.id}>
                      <div className="key-pool-meta-grid">
                        <label>
                          备注名
                          <input
                            aria-label={`备注名 ${item.id}`}
                            value={item.label}
                            placeholder="默认 Key"
                            onChange={(e) => patchPoolMeta(item.id, { label: e.target.value })}
                          />
                        </label>
                        <label className="inline-check key-pool-check">
                          <input
                            type="checkbox"
                            aria-label={`启用 ${item.id}`}
                            checked={item.enabled}
                            onChange={(e) => patchPoolMeta(item.id, { enabled: e.target.checked })}
                          />
                          <span>启用</span>
                        </label>
                        <label>
                          优先级（小优先）
                          <input
                            type="number"
                            aria-label={`优先级 ${item.id}`}
                            value={item.priority}
                            onChange={(e) => patchPoolMeta(item.id, { priority: Math.floor(Number(e.target.value) || 0) })}
                          />
                        </label>
                        <div className="key-pool-status">
                          {configured ? (
                            <span className="pill pill-ok">已配置 {st.masked ?? "***"}</span>
                          ) : (
                            <span className="pill pill-warn">未配置 Key</span>
                          )}
                        </div>
                      </div>
                      <div className="key-pool-secret-row">
                        <input
                          type="password"
                          className="grow"
                          aria-label={`密钥输入 ${item.id}`}
                          placeholder={draft.isNew ? "请先保存入口后再设置密钥" : (configured ? "输入新密钥以更换" : "输入受控 API Key")}
                          value={keyDrafts[item.id] ?? ""}
                          disabled={keyBusy}
                          onChange={(e) => setKeyDrafts((prev) => ({ ...prev, [item.id]: e.target.value }))}
                        />
                        <button
                          type="button"
                          aria-label={`设置 Key ${item.id}`}
                          disabled={keyBusy}
                          onClick={() => void setPoolSecret(item)}
                        >
                          {configured ? "更换 Key" : "设置 Key"}
                        </button>
                        <button
                          type="button"
                          className="danger-outline"
                          aria-label={`删除 Key ${item.id}`}
                          disabled={keyBusy}
                          onClick={() => void removePoolKey(item)}
                        >
                          删除
                        </button>
                      </div>
                    </div>
                  );
                })}
              </div>
            )}
            <p className="hint">备注、启停与优先级在底部「保存」时写入入口配置（仅元数据，不含密钥明文）；密钥设置/删除即时生效。</p>
            {keyMsg && <div className={`msg ${keyMsg.kind}`} role={keyMsg.kind === "err" ? "alert" : "status"}>{keyMsg.text}</div>}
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
                  ref={fetchModelsBtnRef}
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
                    <div className="model-field-row">
                      <label className="model-field">
                        <span>模型 ID</span>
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
                      </label>
                      <label className="model-field">
                        <span>显示名</span>
                        <input
                          value={m.display_name ?? ""}
                          placeholder={`默认 ${m.id || "模型"}（${draft.display_name || keyTrimmed || "入口"}）`}
                          onChange={(e) => {
                            const next = draft.models.map((item, j) =>
                              j === mi ? { ...item, display_name: e.target.value } : item,
                            );
                            patch({ models: next });
                          }}
                        />
                      </label>
                      <label className="model-field">
                        <span>上下文窗口</span>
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
                      </label>
                      <div className="model-remove-cell">
                        <button
                          className="link-btn"
                          onClick={() => patch({ models: draft.models.filter((_, j) => j !== mi) })}
                        >
                          移除
                        </button>
                      </div>
                    </div>
                    <ReasoningLevelsEditor
                      levels={m.supported_reasoning_levels}
                      defaultLevel={m.default_reasoning_level}
                      onChange={({ levels, defaultLevel }) => patchModel(mi, {
                        supported_reasoning_levels: levels,
                        default_reasoning_level: defaultLevel,
                      })}
                      ariaLabel={`模型 ${m.id || mi + 1} 推理强度`}
                    />                  </div>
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
          metadataAvailable={metadataAvailable}
          metadataEnriched={metadataEnriched}
          existingIds={draft.models.map((m) => m.id)}
          loading={fetching}
          onRefresh={() => void runFetchModels()}
          onApply={(ids) => {
            patch({ models: mergeSelectedModels(draft.models, ids, fetchedModels) });
            setPickerOpen(false);
          }}
          onClose={() => setPickerOpen(false)}
          returnFocusFallback={pickerReturnFocusFallback}
        />
      )}
    </>
  );
}
