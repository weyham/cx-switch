import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  canApproveValidationReport,
  type SubagentValidationReport,
  type SubagentValidationStepId,
} from "../types";

const STEP_ORDER: SubagentValidationStepId[] = [
  "snapshot",
  "preflight",
  "migrate",
  "resume",
  "turn",
  "original",
];

const STEP_FALLBACK_LABEL: Record<SubagentValidationStepId, string> = {
  snapshot: "副本快照",
  preflight: "只读预检",
  migrate: "隔离迁移",
  resume: "续跑恢复",
  turn: "最小回合",
  original: "原任务核对",
};

function formatTime(value: string): string {
  if (!value) return "—";
  const ms = Date.parse(value.includes("T") ? value : value.replace(" ", "T"));
  return Number.isNaN(ms) ? value : new Date(ms).toLocaleString("zh-CN");
}

function statusClass(status: "passed" | "failed" | "skipped"): string {
  if (status === "passed") return "status-ok";
  if (status === "failed") return "status-err";
  return "status-idle";
}

export default function SubagentValidationDialog({
  threadId,
  title,
  targetProvider,
  targetModel,
  initialReport,
  onReport,
  onClose,
}: {
  threadId: string;
  title?: string | null;
  targetProvider: string;
  targetModel: string;
  initialReport?: SubagentValidationReport | null;
  onReport: (report: SubagentValidationReport | null) => void;
  onClose: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const runningRef = useRef(false);
  const [running, setRunning] = useState(false);
  const [report, setReport] = useState<SubagentValidationReport | null>(initialReport ?? null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    const node = dialog.current;
    node?.showModal();
    return () => node?.close();
  }, []);

  const closeSafely = () => {
    if (runningRef.current) return;
    onClose();
  };

  const startValidation = async () => {
    if (runningRef.current) return;
    if (!targetProvider.trim() || !targetModel.trim()) {
      setError("该队列项缺少目标提供商或目标模型，无法进行副本验收");
      return;
    }
    runningRef.current = true;
    setRunning(true);
    setError(null);
    setReport(null);
    onReport(null);
    try {
      const result = await invoke<SubagentValidationReport>("validate_subagent_migration", {
        threadId,
        targetProvider,
        targetModel,
      });
      setReport(result);
      onReport(result);
    } catch (e) {
      setError(`副本验收调用失败：${e}`);
      onReport(null);
    } finally {
      runningRef.current = false;
      setRunning(false);
    }
  };

  const strictPass = report
    ? canApproveValidationReport({ threadId, targetProvider, targetModel }, report)
    : false;
  const targetMatch = report
    ? report.threadId === threadId &&
      report.targetProvider === targetProvider &&
      report.targetModel === targetModel
    : false;

  return (
    <dialog
      ref={dialog}
      className="modal migration-preview subagent-validation-modal"
      aria-labelledby="subagent-validation-title"
      onCancel={(e) => {
        if (runningRef.current) e.preventDefault();
        else closeSafely();
      }}
    >
      <div className="page-head">
        <h2 id="subagent-validation-title">副本验收 · {title ?? threadId}</h2>
        <button disabled={running} onClick={closeSafely}>关闭</button>
      </div>

      <p className="hint">
        目标提供商：<strong>{targetProvider || "未知"}</strong> · 目标模型：<strong>{targetModel || "未知"}</strong>
      </p>
      <div className="msg status-queue" role="note">
        最小续跑会将该任务副本的上下文发送给目标上游；原任务不修改
      </div>
      {!report && !running && !error && (
        <p className="hint">尚未开始验收。确认目标无误后点击「开始副本验收」才会发起联网验证。</p>
      )}
      {running && <p className="hint" role="status">正在进行副本验收，请稍候（验收期间不可关闭弹窗）…</p>}
      {error && <div className="msg err" role="alert">{error}</div>}

      <div className="validation-steps">
        {STEP_ORDER.map((id, index) => {
          const step = report?.steps.find((s) => s.id === id);
          return (
            <div
              key={id}
              className="validation-step"
              data-step={id}
              data-status={step ? step.status : "pending"}
            >
              <div className="validation-step-head">
                <span className="validation-step-label">
                  {index + 1}. {step?.label ?? STEP_FALLBACK_LABEL[id]}
                </span>
                <span className={`status-chip ${step ? statusClass(step.status) : ""}`}>
                  {step ? step.status : "未执行"}
                </span>
              </div>
              {step?.detail && <div className="hint validation-step-detail">{step.detail}</div>}
            </div>
          );
        })}
      </div>

      {report && !running && (
        <div className="validation-summary">
          <div className={strictPass ? "msg ok" : "msg err"} role="status">
            {strictPass ? "验收通过" : report.status === "failed" ? "验收失败" : "验收结果不可放行"}
          </div>
          {report.originalUnchanged ? (
            strictPass && <p className="hint status-ok">原任务未变化（originalUnchanged=true）</p>
          ) : (
            <div className="msg err" role="alert">原任务已变化（originalUnchanged=false），禁止放行执行</div>
          )}
          {!targetMatch && (
            <div className="msg err" role="alert">报告目标与当前队列项不一致，不可放行执行</div>
          )}
          {report.status === "passed" && !report.canApprove && (
            <div className="msg err" role="alert">报告 canApprove=false，不可放行执行</div>
          )}
          <p className="hint">
            开始：{formatTime(report.startedAt)} · 完成：{formatTime(report.finishedAt)}
          </p>
          {strictPass && (
            <p className="hint">关闭本报告后，在队列项点击「确认验收结果并允许执行」才会放行（不会自动执行）。</p>
          )}
        </div>
      )}

      <div className="dialog-actions">
        {report && !running ? (
          <button disabled={running} onClick={() => void startValidation()}>重新验收</button>
        ) : (
          <button
            className="primary"
            disabled={running || !targetProvider.trim() || !targetModel.trim()}
            onClick={() => void startValidation()}
          >
            {running ? "正在副本验收…" : "开始副本验收"}
          </button>
        )}
        <button disabled={running} onClick={closeSafely}>关闭</button>
      </div>
    </dialog>
  );
}