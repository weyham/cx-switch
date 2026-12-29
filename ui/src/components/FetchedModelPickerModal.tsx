import { useMemo, useState } from "react";
import type { FetchedModel } from "../types";
import type { FocusTargetLike } from "../focusRestore";
import { useModalFocusTrap } from "../focusTrap";

export default function FetchedModelPickerModal({
  fetched,
  urlUsed,
  metadataAvailable,
  metadataEnriched,
  existingIds,
  loading,
  onRefresh,
  onApply,
  onClose,
  returnFocusFallback,
}: {
  fetched: FetchedModel[];
  urlUsed: string | null;
  metadataAvailable?: boolean;
  metadataEnriched?: boolean;
  existingIds: string[];
  loading: boolean;
  onRefresh: () => void;
  onApply: (selectedIds: string[]) => void;
  onClose: () => void;
  returnFocusFallback?: () => FocusTargetLike | null;
}) {
  const [query, setQuery] = useState("");
  const [onlySelected, setOnlySelected] = useState(false);
  const [selected, setSelected] = useState<Set<string>>(() => new Set(existingIds.map((s) => s.trim()).filter(Boolean)));
  const trapContainerRef = useModalFocusTrap(onClose, returnFocusFallback);

  const fetchedIdSet = useMemo(() => new Set(fetched.map((m) => m.id)), [fetched]);
  const existingIdSet = useMemo(() => new Set(existingIds.map((s) => s.trim()).filter(Boolean)), [existingIds]);

  const missingFromUpstream = useMemo(
    () =>
      existingIds
        .map((id) => id.trim())
        .filter((id, idx, arr) => id.length > 0 && !fetchedIdSet.has(id) && arr.indexOf(id) === idx),
    [existingIds, fetchedIdSet],
  );

  const q = query.trim().toLowerCase();
  const visibleMissing = useMemo(
    () =>
      missingFromUpstream.filter((id) => {
        if (onlySelected && !selected.has(id)) return false;
        return !q || id.toLowerCase().includes(q);
      }),
    [missingFromUpstream, onlySelected, selected, q],
  );

  const visibleFetched = useMemo(
    () =>
      fetched.filter((m) => {
        if (onlySelected && !selected.has(m.id)) return false;
        if (!q) return true;
        return m.id.toLowerCase().includes(q) || (m.ownedBy ?? "").toLowerCase().includes(q);
      }),
    [fetched, onlySelected, selected, q],
  );

  const toggle = (id: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const selectAllVisible = () => {
    setSelected((prev) => {
      const next = new Set(prev);
      for (const id of visibleMissing) next.add(id);
      for (const m of visibleFetched) next.add(m.id);
      return next;
    });
  };

  const clearVisible = () => {
    setSelected((prev) => {
      const next = new Set(prev);
      for (const id of visibleMissing) next.delete(id);
      for (const m of visibleFetched) next.delete(m.id);
      return next;
    });
  };

  const orderedSelected = () => {
    const result: string[] = [];
    for (const id of existingIds) {
      const trimmed = id.trim();
      if (trimmed && selected.has(trimmed) && !result.includes(trimmed)) result.push(trimmed);
    }
    for (const m of fetched) {
      if (selected.has(m.id) && !result.includes(m.id)) result.push(m.id);
    }
    return result;
  };

  return (
    <div className="modal-overlay nested-modal-overlay" role="dialog" aria-modal="true" aria-label="选择上游模型">
      <div className="modal picker-modal" ref={trapContainerRef} tabIndex={-1}>
        <div className="page-head">
          <div>
            <h2>选择模型</h2>
            {urlUsed && <div className="hint picker-url">来源：{urlUsed}</div>}
            {metadataEnriched === true && <div className="hint">已用 models.dev 补全新模型的空字段，可在编辑行中继续修改。</div>}
            {metadataAvailable === true && metadataEnriched === false && (
              <div className="hint">目录可用，未匹配到可补全字段，可手动编辑</div>
            )}
            {metadataAvailable === false && <div className="hint">元数据服务不可用，新模型的档位和窗口可手动编辑。</div>}
          </div>
          <button onClick={onClose}>关闭</button>
        </div>

        <div className="picker-toolbar">
          <input
            className="grow"
            value={query}
            placeholder="搜索模型 ID 或归属…"
            onChange={(e) => setQuery(e.target.value)}
          />
          <label className="inline-check">
            <input type="checkbox" checked={onlySelected} onChange={(e) => setOnlySelected(e.target.checked)} />
            <span>仅看已选</span>
          </label>
          <button disabled={loading} onClick={onRefresh}>
            {loading ? "刷新中…" : "刷新"}
          </button>
          <button onClick={selectAllVisible}>全选可见</button>
          <button onClick={clearVisible}>清空可见</button>
        </div>

        <div className="picker-list">
          {visibleMissing.length > 0 && (
            <div className="picker-group">
              <div className="picker-group-title">当前已配置（上游未返回）</div>
              {visibleMissing.map((id) => (
                <label className="picker-item" key={`missing-${id}`}>
                  <input type="checkbox" checked={selected.has(id)} onChange={() => toggle(id)} />
                  <code className="picker-model-id">{id}</code>
                  <span className="pill pill-warn">未在响应中</span>
                </label>
              ))}
            </div>
          )}

          {visibleFetched.length > 0 && (
            <div className="picker-group">
              <div className="picker-group-title">上游返回模型（{visibleFetched.length}）</div>
              {visibleFetched.map((m) => (
                <label className="picker-item" key={m.id}>
                  <input type="checkbox" checked={selected.has(m.id)} onChange={() => toggle(m.id)} />
                  <code className="picker-model-id">{m.id}</code>
                  <span className="picker-meta">
                    {m.ownedBy && <span className="pill pill-muted">{m.ownedBy}</span>}
                    {existingIdSet.has(m.id) && <span className="pill pill-ok">已配置</span>}
                  </span>
                </label>
              ))}
            </div>
          )}

          {visibleMissing.length === 0 && visibleFetched.length === 0 && (
            <div className="picker-empty hint">没有匹配的模型。</div>
          )}
        </div>

        <div className="modal-footer">
          <span className="hint">已选 {selected.size} 个模型</span>
          <div className="modal-footer-actions">
            <button onClick={onClose}>取消</button>
            <button className="primary" onClick={() => onApply(orderedSelected())}>
              应用（已选 {selected.size} 个）
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
