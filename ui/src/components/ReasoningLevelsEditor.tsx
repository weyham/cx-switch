import { canonicalReasoningLevels, fallbackReasoningLevel, REASONING_LEVELS } from "../reasoning";

interface ReasoningChange {
  levels: string[] | null;
  defaultLevel: string | null;
}

function levelText(level: string): string {
  return level === "none" ? "关闭思考" : level;
}

export default function ReasoningLevelsEditor({
  levels,
  defaultLevel,
  onChange,
  ariaLabel = "推理强度",
}: {
  levels?: readonly string[] | null;
  defaultLevel?: string | null;
  onChange: (next: ReasoningChange) => void;
  ariaLabel?: string;
}) {
  const canonical = canonicalReasoningLevels(levels);
  const explicitDefault = defaultLevel?.trim().toLowerCase();
  const hasExplicitDefault = Boolean(explicitDefault && canonical?.includes(explicitDefault));
  const autoLabel = fallbackReasoningLevel(canonical, defaultLevel);
  const autoText = autoLabel ? `${levelText(autoLabel)}（自动）` : "继承默认";

  const update = (nextLevels: string[] | null) => {
    const nextDefault = defaultLevel && nextLevels?.includes(defaultLevel) ? defaultLevel : null;
    onChange({ levels: nextLevels, defaultLevel: nextDefault });
  };

  return (
    <div className="reasoning-editor" role="group" aria-label={ariaLabel}>
      <span className="reasoning-field-label">推理强度</span>
      <div className="reasoning-chip-list" role="group" aria-label={`${ariaLabel}档位多选`}>
        {REASONING_LEVELS.map((level) => {
          const checked = canonical?.includes(level) ?? false;
          return (
            <label
              key={level}
              className={`reasoning-chip reasoning-level-option${checked ? " active" : ""}`}
              title={level === "none" ? "none：关闭思考" : level}
            >
              <input
                type="checkbox"
                checked={checked}
                onChange={() => {
                  const next = checked
                    ? (canonical ?? []).filter((item) => item !== level)
                    : [...(canonical ?? []), level];
                  update(canonicalReasoningLevels(next));
                }}
              />
              <span>{levelText(level)}</span>
            </label>
          );
        })}
      </div>
      {!canonical ? <span className="reasoning-inherit-tag">继承默认</span> : (
        <button type="button" className="link-btn reasoning-clear-btn" onClick={() => update(null)}>清空</button>
      )}
      <label className="reasoning-default-field">
        <span>默认推理强度</span>
        <select
          aria-label={`${ariaLabel}默认推理强度`}
          disabled={!canonical}
          value={hasExplicitDefault ? explicitDefault! : ""}
          onChange={(event) => {
            if (!canonical) return;
            onChange({ levels: canonical, defaultLevel: event.target.value || null });
          }}
        >
          <option value="">{canonical ? autoText : "继承默认"}</option>
          {canonical?.map((level) => <option key={level} value={level}>{levelText(level)}</option>)}
        </select>
      </label>
    </div>
  );
}
