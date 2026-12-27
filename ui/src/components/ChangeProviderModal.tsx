import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type {
  MigrationModelOption,
  MigrationTargetOptions,
  ProviderChangeReport,
  RegisteredProvider,
  TaskSummary,
} from "../types";

export default function ChangeProviderModal({
  tasks,
  registeredProviders,
  defaultProvider,
  codexRunning,
  onClose,
  onSuccess,
}: {
  tasks: TaskSummary[];
  registeredProviders: RegisteredProvider[];
  defaultProvider: string;
  codexRunning: boolean;
  onClose: () => void;
  onSuccess: (report: ProviderChangeReport, targetProvider: string) => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const initialTarget =
    (registeredProviders.find((p) => p.isActive)?.id ?? defaultProvider) ||
    registeredProviders[0]?.id ||
    "openai";
  const [targetProvider, setTargetProvider] = useState(initialTarget);
  const [options, setOptions] = useState<MigrationTargetOptions | null>(null);
  const [targetModel, setTargetModel] = useState("");
  const [loadingOpts, setLoadingOpts] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const node = dialog.current;
    node?.showModal();
    return () => node?.close();
  }, []);

  useEffect(() => {
    let cancelled = false;
    setLoadingOpts(true);
    setError(null);
    invoke<MigrationTargetOptions>("get_migration_target_options", { targetProvider })
      .then((opts) => {
        if (cancelled) return;
        setOptions(opts);
        setTargetModel(opts.defaultModel ?? opts.candidateModels[0] ?? "");
      })
      .catch((e) => {
        if (!cancelled) setError(`${e}`);
      })
      .finally(() => {
        if (!cancelled) setLoadingOpts(false);
      });
    return () => {
      cancelled = true;
    };
  }, [targetProvider]);

  const regIds = new Set(registeredProviders.map((p) => p.id));
  const unregisteredSources = [
    ...new Set(
      tasks
        .map((t) => t.modelProvider)
        .filter((p): p is string => Boolean(p && !regIds.has(p))),
    ),
  ];

  const handleConfirm = async () => {
    const model = targetModel.trim();
    if (!targetProvider.trim() || !model) {
      setError("请选择或输入目标模型");
      return;
    }
    setSubmitting(true);
    setError(null);
    try {
      const report = await invoke<ProviderChangeReport>("enqueue_provider_change", {
        threadIds: tasks.map((t) => t.threadId),
        targetProvider,
        targetModel: model,
      });
      onSuccess(report, targetProvider);
    } catch (e) {
      setError(`${e}`);
    } finally {
      setSubmitting(false);
    }
  };

  const modelOptions: MigrationModelOption[] = options
    ? options.candidateModelOptions && options.candidateModelOptions.length > 0
      ? options.candidateModelOptions
      : options.candidateModels.map((m) => ({
          id: m,
          displayName: m,
          group: null,
          realModel: m,
        }))
    : [];
  const hasGroups = modelOptions.some((m) => Boolean(m.group));
  const groupedOptions: Array<{ group: string | null; items: MigrationModelOption[] }> = [];
  if (hasGroups) {
    const byGroup = new Map<string, MigrationModelOption[]>();
    for (const m of modelOptions) {
      const key = m.group ?? "";
      let list = byGroup.get(key);
      if (!list) {
        list = [];
        byGroup.set(key, list);
        groupedOptions.push({ group: m.group, items: list });
      }
      list.push(m);
    }
  }

  return (
    <dialog
      ref={dialog}
      className="modal migration-preview change-provider-modal"
      aria-labelledby="change-provider-title"
      onCancel={onClose}
    >
      <div className="page-head">
        <h2 id="change-provider-title">更改提供商（{tasks.length} 个任务）</h2>
        <button onClick={onClose}>关闭</button>
      </div>

      {unregisteredSources.length > 0 && (
        <div className="hint cp-legacy-note">
          已选任务当前来源：{unregisteredSources.join("、")}（未登记）
        </div>
      )}

      <div className="cp-section">
        <div className="cp-label">目标提供商</div>
        <div className="cp-provider-list" role="radiogroup" aria-label="目标提供商">
          {registeredProviders.map((p) => (
            <label
              key={p.id}
              className={`cp-provider-item ${targetProvider === p.id ? "active" : ""}`}
            >
              <input
                type="radio"
                name="target-provider"
                value={p.id}
                checked={targetProvider === p.id}
                onChange={() => setTargetProvider(p.id)}
              />
              <span className="cp-provider-name">{p.name}</span>
              <code className="cp-provider-id">{p.id}</code>
              {p.isActive && <span className="pill pill-ok">当前活跃</span>}
            </label>
          ))}
        </div>
      </div>

      <div className="cp-section">
        <div className="cp-label">目标模型</div>
        {loadingOpts ? (
          <p className="hint">正在加载候选模型…</p>
        ) : modelOptions.length > 0 ? (
          <select
            className="cp-model-input"
            aria-label="目标模型"
            value={targetModel}
            onChange={(e) => setTargetModel(e.target.value)}
          >
            {hasGroups
              ? groupedOptions.map((g) =>
                  g.group ? (
                    <optgroup key={g.group} label={g.group}>
                      {g.items.map((m) => (
                        <option key={m.id} value={m.id}>{m.displayName}</option>
                      ))}
                    </optgroup>
                  ) : (
                    g.items.map((m) => (
                      <option key={m.id} value={m.id}>{m.displayName}</option>
                    ))
                  ),
                )
              : modelOptions.map((m) => (
                  <option key={m.id} value={m.id}>{m.displayName}</option>
                ))}
          </select>
        ) : (
          <input
            className="cp-model-input"
            aria-label="目标模型"
            placeholder="请输入与目标提供商兼容的模型名"
            value={targetModel}
            onChange={(e) => setTargetModel(e.target.value)}
          />
        )}
        {options?.sourceNote && <p className="hint">{options.sourceNote}</p>}
        {options?.missingKeyWarning && (
          <div className="msg err">{options.missingKeyWarning}</div>
        )}
      </div>

      <p className="hint">
        改动将在 Codex 完全退出后串行执行，改前创建一致备份；也支持在同一提供商下切换模型。已是目标提供商和模型、已归档或跨提供商迁移时含复杂检查点的任务会自动跳过。
        {codexRunning ? " 当前 Codex 正在运行，确认后将先进入队列。" : ""}
      </p>

      {error && <div className="msg err" role="alert">{error}</div>}

      <div className="dialog-actions">
        <button disabled={submitting} onClick={onClose}>取消</button>
        <button
          className="primary"
          disabled={submitting || loadingOpts || !targetModel.trim()}
          onClick={() => void handleConfirm()}
        >
          {submitting ? "提交中…" : "确认入队"}
        </button>
      </div>
    </dialog>
  );
}
