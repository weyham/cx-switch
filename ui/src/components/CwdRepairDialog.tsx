import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { ProviderChangeReport, TaskSummary } from "../types";

function displayId(id: string) {
  return id.length > 16 ? `${id.slice(0, 16)}…` : id;
}

export default function CwdRepairDialog({
  tasks,
  codexRunning,
  onClose,
  onSuccess,
}: {
  tasks: TaskSummary[];
  codexRunning: boolean;
  onClose: () => void;
  onSuccess: (report: ProviderChangeReport) => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [targetCwd, setTargetCwd] = useState("");
  const [selecting, setSelecting] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const submittingRef = useRef(false);
  const [error, setError] = useState<string | null>(null);
  const validTasks = tasks.filter(
    (task) => task.cwdExists === false && task.archived !== true && task.source !== "guardian_review",
  );
  const hasInvalidTasks = tasks.length === 0 || validTasks.length !== tasks.length;

  useEffect(() => {
    const node = dialog.current;
    node?.showModal();
    return () => node?.close();
  }, []);

  const chooseDirectory = async () => {
    setSelecting(true);
    setError(null);
    try {
      const selected = await invoke<string | null>("pick_directory");
      if (selected) setTargetCwd(selected);
    } catch (e) {
      setError(`${e}`);
    } finally {
      setSelecting(false);
    }
  };

  const submit = async () => {
    if (hasInvalidTasks) {
      setError("所选任务中包含工作目录未失效的任务，不能执行工作目录修复");
      return;
    }
    if (!targetCwd.trim()) {
      setError("请选择一个现有工作目录");
      return;
    }
    if (submittingRef.current) return;
    submittingRef.current = true;
    setSubmitting(true);
    setError(null);
    try {
      const report = await invoke<ProviderChangeReport>("enqueue_cwd_repair", {
        threadIds: validTasks.map((task) => task.threadId),
        targetCwd: targetCwd.trim(),
      });
      onSuccess(report);
    } catch (e) {
      setError(`${e}`);
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
    }
  };

  return (
    <dialog ref={dialog} className="modal migration-preview cwd-repair-modal" aria-labelledby="cwd-repair-title" onCancel={onClose}>
      <div className="page-head">
        <h2 id="cwd-repair-title">修复工作目录（{tasks.length} 个任务）</h2>
        <button onClick={onClose}>关闭</button>
      </div>
      <p className="hint">此操作只用于工作目录已失效的任务，不会更改模型或提供商，也不会创建目录或修改项目归属。</p>
      <div className="tc-delete-list">
        {tasks.map((task) => (
          <div className="tc-delete-item" key={task.threadId}>
            <div>
              <strong>{task.title ?? displayId(task.threadId)}</strong>
              <span className="hint"> · {task.project ?? "未归属项目"}</span>
            </div>
            <span className="chip warn-chip">目录失效</span>
          </div>
        ))}
      </div>
      <div className="repair-row">
        <input className="grow" aria-label="新的工作目录" placeholder="选择一个新的现有工作目录" value={targetCwd} onChange={(event) => setTargetCwd(event.target.value)} />
        <button disabled={selecting || submitting} onClick={() => void chooseDirectory()}>{selecting ? "选择中…" : "选择目录"}</button>
      </div>
      <p className="hint">目录必须已经存在。{codexRunning ? "当前 Codex 正在运行，确认后将先进入队列，退出后执行。" : "确认后立即进入修复队列。"}</p>
      {hasInvalidTasks && <div className="msg err">包含非工作目录失效的任务，已阻止提交。</div>}
      {error && <div className="msg err" role="alert">{error}</div>}
      <div className="dialog-actions">
        <button disabled={submitting} onClick={onClose}>取消</button>
        <button className="primary" disabled={submitting || selecting || hasInvalidTasks || !targetCwd.trim()} onClick={() => void submit()}>
          {submitting ? "提交中…" : codexRunning ? "确认并排队修复" : "确认修复"}
        </button>
      </div>
    </dialog>
  );
}
