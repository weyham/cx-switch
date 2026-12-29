import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type {
  ImageSlimAction,
  ImageSlimOverride,
  ImageSlimSelectionResult,
  ProviderChangeSkip,
  ThreadImageItem,
  ThreadImagePage,
} from "../types";

const PAGE_SIZE = 12;

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

export default function ImageSlimSelectionDialog({
  threadId,
  title,
  shardFormat,
  onClose,
  onDone,
}: {
  threadId: string;
  title?: string | null;
  shardFormat?: string | null;
  onClose: () => void;
  onDone: (report: { enqueued: number; skipped: ProviderChangeSkip[] }) => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [knownItems, setKnownItems] = useState<Record<string, ThreadImageItem>>({});
  const loadSeqRef = useRef(0);
  const baselineFpRef = useRef<string | null>(null);
  const submittingRef = useRef(false);

  const [cursor, setCursor] = useState<string | null>(null);
  const [prevCursors, setPrevCursors] = useState<(string | null)[]>([]);
  const [reloadSeq, setReloadSeq] = useState(0);
  const [items, setItems] = useState<ThreadImageItem[]>([]);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [fingerprint, setFingerprint] = useState("");
  const [pageWritable, setPageWritable] = useState(true);
  const [pageLoaded, setPageLoaded] = useState(false);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [choices, setChoices] = useState<Record<string, ImageSlimAction>>({});
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState<string | null>(null);
  const [needsPreviewRefresh, setNeedsPreviewRefresh] = useState(false);

  const isZst = Boolean(shardFormat && shardFormat.endsWith(".zst"));
  const taskReadOnly = isZst || (pageLoaded && !pageWritable);

  useEffect(() => {
    const node = dialog.current;
    node?.showModal();
    return () => node?.close();
  }, []);

  useEffect(() => {
    const seq = ++loadSeqRef.current;
    invoke<ThreadImagePage>("list_thread_images", { threadId, cursor, pageSize: PAGE_SIZE })
      .then((page) => {
        if (seq !== loadSeqRef.current) return;
        setKnownItems((prev) => {
          const merged = { ...prev };
          for (const item of page.items ?? []) merged[item.imageId] = item;
          return merged;
        });
        setItems(page.items ?? []);
        setNextCursor(page.nextCursor ?? null);
        const pageFp = page.sourceFingerprint ?? "";
        if (baselineFpRef.current === null) {
          baselineFpRef.current = pageFp;
          setFingerprint(pageFp);
        } else if (pageFp !== baselineFpRef.current) {
          setNeedsPreviewRefresh(true);
        }
        setPageWritable(page.writable !== false);
        setPageLoaded(true);
        setLoadError(null);
        setLoading(false);
      })
      .catch((e) => {
        if (seq !== loadSeqRef.current) return;
        setLoadError(`${e}`);
        setItems([]);
        setNextCursor(null);
        setPageLoaded(false);
        setLoading(false);
      });
  }, [threadId, cursor, reloadSeq]);

  const resetLoadingFlag = () => {
    setLoading(true);
    setLoadError(null);
    setPageLoaded(false);
  };
  const closeSafely = () => {
    if (submittingRef.current) return;
    onClose();
  };

  const isItemEditable = (item: ThreadImageItem) =>
    item.writable && !taskReadOnly && !submitting && !needsPreviewRefresh;

  const setItemAction = (item: ThreadImageItem, action: ImageSlimAction) => {
    if (!isItemEditable(item)) return;
    setChoices((prev) => {
      const next = { ...prev };
      if (action === item.defaultAction) delete next[item.imageId];
      else next[item.imageId] = action;
      return next;
    });
  };

  const applyToCurrentPage = (mode: "default" | ImageSlimAction) => {
    if (taskReadOnly || submitting || needsPreviewRefresh) return;
    setChoices((prev) => {
      const next = { ...prev };
      for (const item of items) {
        if (!item.writable) continue;
        if (mode === "default" || item.defaultAction === mode) delete next[item.imageId];
        else next[item.imageId] = mode;
      }
      return next;
    });
  };

  const goNext = () => {
    if (loading || !nextCursor || nextCursor === cursor) return;
    resetLoadingFlag();
    setPrevCursors((prev) => [...prev, cursor]);
    setCursor(nextCursor);
  };

  const goPrev = () => {
    if (loading || prevCursors.length === 0) return;
    const last = prevCursors[prevCursors.length - 1];
    resetLoadingFlag();
    setPrevCursors((prev) => prev.slice(0, -1));
    setCursor(last);
  };

  const reloadPreview = () => {
    if (submitting) return;
    baselineFpRef.current = null;
    setFingerprint("");
    setKnownItems({});
    setChoices({});
    setItems([]);
    setNextCursor(null);
    setNeedsPreviewRefresh(false);
    setSubmitError(null);
    setPrevCursors([]);
    resetLoadingFlag();
    if (cursor !== null) setCursor(null);
    else setReloadSeq((n) => n + 1);
  };

  const actionOf = (item: ThreadImageItem): ImageSlimAction =>
    choices[item.imageId] ?? item.defaultAction;

  let slimCount = 0;
  let keepCount = 0;
  let writableSlimCount = 0;
  for (const item of Object.values(knownItems)) {
    const action = choices[item.imageId] ?? item.defaultAction;
    if (action === "slim") slimCount += 1;
    else keepCount += 1;
    if (item.writable && action === "slim") writableSlimCount += 1;
  }
  const overrides: ImageSlimOverride[] = Object.entries(choices)
    .filter(([id, action]) => {
      const item = knownItems[id];
      return Boolean(item && item.writable && item.defaultAction !== action);
    })
    .map(([id, action]) => ({ imageId: id, action }))
    .sort((a, b) => a.imageId.localeCompare(b.imageId));

  const pageNum = prevCursors.length + 1;
  const canSubmit =
    !loading &&
    !submitting &&
    !taskReadOnly &&
    !needsPreviewRefresh &&
    items.length > 0 &&
    writableSlimCount > 0 &&
    Boolean(fingerprint);

  const handleSubmit = async () => {
    if (submittingRef.current || !canSubmit) return;
    submittingRef.current = true;
    setSubmitting(true);
    setSubmitError(null);
    try {
      const raw = await invoke<ImageSlimSelectionResult>("enqueue_image_slim_selection", {
        threadId,
        sourceFingerprint: fingerprint,
        overrides,
      });
      const enqueued = typeof raw?.enqueued === "number" ? raw.enqueued : 1;
      const skipped: ProviderChangeSkip[] = (raw?.skipped ?? []).map((s) => ({
        threadId: s.threadId ?? threadId,
        reason: s.reason ?? "未入队",
      }));
      onDone({ enqueued, skipped });
    } catch (e) {
      const msg = `${e}`;
      if (/指纹|fingerprint|变化|已变更|已修改|stale|mismatch/i.test(msg)) {
        setNeedsPreviewRefresh(true);
        setSubmitError(null);
      } else {
        setSubmitError(`提交入队失败：${msg}`);
      }
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
    }
  };

  return (
    <dialog
      ref={dialog}
      className="modal migration-preview image-slim-modal"
      aria-labelledby="image-slim-select-title"
      onCancel={(e) => {
        if (submittingRef.current) e.preventDefault();
        else closeSafely();
      }}
    >
      <div className="page-head">
        <h2 id="image-slim-select-title">选择图片瘦身 · {title ?? threadId}</h2>
        <button disabled={submitting} onClick={closeSafely}>关闭</button>
      </div>

      <div className="repair-banner warn image-slim-risk">
        <div className="repair-banner-text">
          <strong>离线历史图片瘦身风险说明</strong>
          <span>
            永久替换历史中超大工具图片（默认 &gt; 64 KB 且超出保留最近 5 张的部分）会改写 rollout 文件；
            执行前会创建带时间戳备份、回填子分片血缘偏移并重置分页历史投影。仅入队不立即执行，且 Codex 必须完全退出。
          </span>
        </div>
      </div>

      {taskReadOnly && (
        <div className="msg status-queue" role="note">
          {isZst ? ".zst 压缩分片为只读预览，不支持离线图片瘦身入队。" : "该任务分片为只读（writable=false），仅可预览，不可提交。"}
        </div>
      )}

      <div className="image-preview-summary">
        <strong>共选择瘦身 {slimCount} / 保留 {keepCount}</strong>
        <span className="hint">（按已加载预览统计；未改项按默认规则处理，入队只传差异项）</span>
      </div>

      <div className="image-preview-toolbar">
        <div className="image-page-controls">
          <button disabled={loading || submitting || prevCursors.length === 0} onClick={goPrev}>
            上一步
          </button>
          <span className="hint">第 {pageNum} 页</span>
          <button disabled={loading || submitting || !nextCursor} onClick={goNext}>
            下一步
          </button>
          <span className="hint">{nextCursor ? "还有下一页" : "没有下一页"}</span>
        </div>
        <div className="image-page-actions">
          <button disabled={loading || taskReadOnly || submitting || needsPreviewRefresh} onClick={() => applyToCurrentPage("default")}>
            恢复本页默认
          </button>
          <button disabled={loading || taskReadOnly || submitting || needsPreviewRefresh} onClick={() => applyToCurrentPage("keep")}>
            本页全部保留
          </button>
          <button disabled={loading || taskReadOnly || submitting || needsPreviewRefresh} onClick={() => applyToCurrentPage("slim")}>
            本页全部瘦身
          </button>
        </div>
      </div>

      {loading && <p className="hint" role="status">正在加载图片缩略图…</p>}
      {loadError && !loading && (
        <div className="msg err" role="alert">
          加载图片预览失败：{loadError}
          <button className="link-btn" onClick={() => { resetLoadingFlag(); setReloadSeq((n) => n + 1); }}>重试加载</button>
        </div>
      )}
      {!loading && !loadError && items.length === 0 && (
        <p className="hint image-preview-empty" role="status">
          {pageNum > 1 ? "本页没有图片。" : "没有可预览的图片。"}
        </p>
      )}

      {!loading && !loadError && items.length > 0 && (
        <div className="image-preview-grid">
          {items.map((item) => {
            const current = actionOf(item);
            const editable = isItemEditable(item);
            return (
              <div
                key={item.imageId}
                className="image-preview-card"
                data-image-id={item.imageId}
                data-action={current}
                data-writable={item.writable && !taskReadOnly ? "true" : "false"}
              >
                <img
                  className="image-preview-thumb"
                  src={item.thumbnailDataUrl}
                  alt={`缩略图 ${item.imageId}`}
                />
                <div className="image-preview-meta">
                  <div title={`字节数 ${item.byteSize}`}>大小：{formatBytes(item.byteSize)}</div>
                  <div className="image-time" title={item.timestamp ?? undefined}>时间：{item.timestamp}</div>
                  <div>
                    {item.mime}
                    {item.width && item.height ? ` · ${item.width}×${item.height}` : ""}
                  </div>
                </div>
                <div className="image-preview-tags">
                  <span className="chip">默认：{item.defaultAction === "slim" ? "瘦身" : "保留"}</span>
                  {item.writable && !taskReadOnly
                    ? <span className="chip">可写</span>
                    : <span className="chip warn-chip">只读</span>}
                </div>
                <div className="image-preview-actions">
                  <button
                    className={current === "keep" ? "secondary-subtle active" : ""}
                    aria-label={`保留图片 ${item.imageId}`}
                    disabled={!editable}
                    onClick={() => setItemAction(item, "keep")}
                  >
                    保留
                  </button>
                  <button
                    className={current === "slim" ? "primary" : ""}
                    aria-label={`瘦身图片 ${item.imageId}`}
                    disabled={!editable}
                    onClick={() => setItemAction(item, "slim")}
                  >
                    瘦身
                  </button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {needsPreviewRefresh && (
        <div className="msg err" role="alert">
          预览期间任务分片已变化，请重新加载预览。当前预览不可直接提交，系统不会自动重试写队列。
          <button className="link-btn" onClick={reloadPreview}>重新预览</button>
        </div>
      )}
      {submitError && <div className="msg err" role="alert">{submitError}</div>}
      {!taskReadOnly && pageLoaded && items.length > 0 && writableSlimCount === 0 && !needsPreviewRefresh && (
        <p className="hint">当前没有可写且最终选择「瘦身」的图片，无法提交入队。</p>
      )}

      <div className="dialog-actions">
        <button className="primary" disabled={!canSubmit} onClick={() => void handleSubmit()}>
          {submitting ? "提交入队中…" : "确认入队（不自动执行）"}
        </button>
        <button disabled={submitting} onClick={closeSafely}>取消</button>
      </div>
    </dialog>
  );
}