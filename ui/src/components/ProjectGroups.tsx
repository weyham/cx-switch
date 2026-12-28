import { useEffect, useRef, type ReactNode } from "react";
import { UNASSIGNED_PROJECT } from "../projectGrouping";

export { UNASSIGNED_PROJECT };

interface ProjectGroupProps<T> {
  name: string;
  rows: T[];
  getRowId: (row: T) => string;
  selectedIds?: ReadonlySet<string>;
  checkableIds?: ReadonlySet<string>;
  onToggleGroup?: (rows: T[]) => void;
  collapsed: boolean;
  onToggleCollapsed: () => void;
  renderRow: (row: T) => ReactNode;
  showCheckboxes?: boolean;
  issueCount?: number;
}

function FolderIcon() {
  return (
    <svg className="project-icon" width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M3 7.5V18a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V9a2 2 0 0 0-2-2h-7l-2-3H5a2 2 0 0 0-2 2z" />
    </svg>
  );
}

export default function ProjectGroup<T>({
  name,
  rows,
  getRowId,
  selectedIds,
  checkableIds,
  onToggleGroup,
  collapsed,
  onToggleCollapsed,
  renderRow,
  showCheckboxes = true,
  issueCount = 0,
}: ProjectGroupProps<T>) {
  const checkboxRef = useRef<HTMLInputElement>(null);
  const checkableRows = showCheckboxes
    ? rows.filter((row) => checkableIds?.has(getRowId(row)))
    : [];
  const selectedCount = checkableRows.filter((row) => selectedIds?.has(getRowId(row))).length;
  const allChecked = checkableRows.length > 0 && selectedCount === checkableRows.length;
  const indeterminate = selectedCount > 0 && selectedCount < checkableRows.length;

  useEffect(() => {
    if (checkboxRef.current) checkboxRef.current.indeterminate = indeterminate;
  }, [indeterminate]);

  return (
    <section className={`project-group ${name === UNASSIGNED_PROJECT ? "project-unassigned" : ""}`} aria-label={`项目 ${name}`}>
      <div className="project-group-head">
        {showCheckboxes && (
          <span className="tc-check-slot">
            <input
              ref={checkboxRef}
              className="project-checkbox"
              type="checkbox"
              aria-label={`全选项目 ${name}`}
              checked={allChecked}
              disabled={checkableRows.length === 0}
              onChange={() => onToggleGroup?.(checkableRows)}
            />
          </span>
        )}
        <FolderIcon />
        <button type="button" className="project-name-button" onClick={onToggleCollapsed} aria-expanded={!collapsed}>
          <strong>{name}</strong>
        </button>
        <span className="project-counts">
          {rows.length} 个任务{issueCount > 0 ? ` · ${issueCount} 个待修复项` : ""}
        </span>
        <button type="button" className="project-collapse" onClick={onToggleCollapsed} aria-label={collapsed ? `展开项目 ${name}` : `收起项目 ${name}`}>
          {collapsed ? "▸" : "▾"}
        </button>
      </div>
      {!collapsed && <div className="project-group-rows">{rows.map((row) => <div key={getRowId(row)} className="project-row-slot">{renderRow(row)}</div>)}</div>}
    </section>
  );
}
