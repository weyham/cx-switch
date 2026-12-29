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
  const [submitStage, setSubmitStage] = useState<string | null>(null);
  const submittingRef = useRef(false);
  const [subagentRiskConfirmed, setSubagentRiskConfirmed] = useState(false);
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
        if (!cancelled) {
          setError(`${e}`);
          setTargetModel("");
        }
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
  const subagentTasks = tasks.filter((task) => task.source === "subagent");
  const regularTasks = tasks.filter((task) => task.source !== "subagent");
  const mixedSubagentSelection = subagentTasks.length > 0 && regularTasks.length > 0;
  const needsSubagentConfirm = subagentTasks.length > 0 && !subagentRiskConfirmed;
  const activeOptions = options?.targetProvider === targetProvider ? options : null;
  const closeSafely = () => {
    if (submittingRef.current) return;
    onClose();
  };

  const enqueueBatch = (ids: string[], model: string) =>
    invoke<ProviderChangeReport>("enqueue_provider_change", {
      threadIds: ids,
      targetProvider,
      targetModel: model,
    });

  const subagentSkips = (reason: string): ProviderChangeReport["skipped"] =>
    subagentTasks.map((task) => ({ threadId: task.threadId, title: task.title ?? null, reason }));

  const handleConfirm = async () => {
    if (!activeOptions || activeOptions.targetProvider !== targetProvider) {
      setError("目标提供商候选尚未加载完成，请稍后重试");
      return;
    }
    const model = targetModel.trim();
    if (!targetProvider.trim() || !model) {
      setError("请选择或输入目标模型");
      return;
    }
    if (needsSubagentConfirm) {
      setError("请先勾选并确认子代理跨提供商风险");
      return;
    }
    if (submittingRef.current) return;
    submittingRef.current = true;
    setSubmitting(true);
    setError(null);
    try {
      if (!mixedSubagentSelection) {
        setSubmitStage("提交中…");
        const report = await enqueueBatch(tasks.map((t) => t.threadId), model);
        onSuccess(report, targetProvider);
        return;
      }

      setSubmitStage("第 1 批：普通任务入队中…");
      let regularReport: ProviderChangeReport;
      try {
        regularReport = await enqueueBatch(regularTasks.map((t) => t.threadId), model);
      } catch (e) {
        setError(`普通任务批入队失败，已停止提交子代理批：${e}`);
        return;
      }

      if (regularReport.enqueued === 0) {
        onSuccess(
          {
            enqueued: regularReport.enqueued,
            skipped: [
              ...(regularReport.skipped ?? []),
              ...subagentSkips("普通任务均未入队，已停止后续子代理提交"),
            ],
          },
          targetProvider,
        );
        return;
      }

      setSubmitStage("第 2 批：子代理任务入队中…");
      try {
        const subReport = await enqueueBatch(subagentTasks.map((t) => t.threadId), model);
        onSuccess(
          {
            enqueued: regularReport.enqueued + subReport.enqueued,
            skipped: [...(regularReport.skipped ?? []), ...(subReport.skipped ?? [])],
          },
          targetProvider,
        );
      } catch (e) {
        onSuccess(
          {
            enqueued: regularReport.enqueued,
            skipped: [
              ...(regularReport.skipped ?? []),
              ...subagentSkips(`未入队：${e}`),
            ],
          },
          targetProvider,
        );
      }
    } catch (e) {
      setError(`${e}`);
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
      setSubmitStage(null);
    }
  };

  const modelOptions: MigrationModelOption[] = activeOptions
    ? activeOptions.candidateModelOptions && activeOptions.candidateModelOptions.length > 0
      ? activeOptions.candidateModelOptions
      : activeOptions.candidateModels.map((m) => ({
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
      onCancel={(e) => {
        if (submittingRef.current) e.preventDefault();
        else closeSafely();
      }}
    >
      <div className="page-head">
        <h2 id="change-provider-title">更改提供商（{tasks.length} 个任务）</h2>
        <button disabled={submitting} onClick={closeSafely}>关闭</button>
      </div>

      {unregisteredSources.length > 0 && (
        <div className="hint cp-legacy-note">
          已选任务当前来源：{unregisteredSources.join("、")}（未登记）
        </div>
      )}
      {subagentTasks.length > 0 && !mixedSubagentSelection && (
        <div className="msg status-queue" role="alert">
          所选为子代理任务（含 fork 来源任务）。更改提供商后，子代理可能因模型能力、推理格式或历史兼容性无法继续运行；入队后保持待副本验收，验收通过前不会执行。
        </div>
      )}
      {mixedSubagentSelection && (
        <div className="repair-result subagent-batch-plan" role="note">
          <p className="hint">第 1 批：普通任务 {regularTasks.length} 个（先入队并作为链路验证）</p>
          <p className="hint">第 2 批：子代理 / fork {subagentTasks.length} 个（仅第 1 批有成功入队后提交；保持待副本验收，不自动放行）</p>
          <p className="hint">系统会自动分批提交，不会向后端发送普通+子代理混批；入队不等于已执行。</p>
          <p className="hint">子代理批更改提供商后可能因模型能力、推理格式或历史兼容性无法继续运行；执行时会写入原任务分片（改前创建备份）。</p>
        </div>
      )}
      {subagentTasks.length > 0 && (
        <label className="inline-check subagent-risk-check">
          <input
            type="checkbox"
            aria-label="单独确认子代理风险"
            checked={subagentRiskConfirmed}
            onChange={(e) => setSubagentRiskConfirmed(e.target.checked)}
          />
          <span>
            {mixedSubagentSelection
              ? "我了解风险，同意普通批成功入队后继续提交子代理批；子代理批仍需副本验收"
              : "我已了解子代理跨提供商风险，单独确认本次仅提交子代理任务"}
          </span>
        </label>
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
                onChange={() => {
                  setTargetProvider(p.id);
                  setTargetModel("");
                  setSubagentRiskConfirmed(false);
                }}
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
        {activeOptions?.sourceNote && <p className="hint">{activeOptions.sourceNote}</p>}
        {activeOptions?.missingKeyWarning && (
          <div className="msg err">{activeOptions.missingKeyWarning}</div>
        )}
      </div>

      <p className="hint">
        改动将在 Codex 完全退出后串行执行，改前创建一致备份；也支持在同一提供商下切换模型。已是目标提供商和模型、已归档或跨提供商迁移时含复杂检查点的任务会自动跳过。
        {codexRunning ? " 当前 Codex 正在运行，确认后将先进入队列。" : ""}
      </p>

      {error && <div className="msg err" role="alert">{error}</div>}

      <div className="dialog-actions">
        <button disabled={submitting} onClick={closeSafely}>取消</button>
        <button
          className="primary"
          disabled={submitting || loadingOpts || !activeOptions || !targetModel.trim() || needsSubagentConfirm}
          onClick={() => void handleConfirm()}
        >
          {submitting
            ? (submitStage ?? "提交中…")
            : mixedSubagentSelection
              ? `按顺序入队（普通 ${regularTasks.length} → 子代理 ${subagentTasks.length}）`
              : subagentTasks.length > 0
                ? `单独确认子代理更改并入队（${subagentTasks.length}）`
                : "确认入队"}
        </button>
      </div>
    </dialog>
  );
}
