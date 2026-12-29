export const REASONING_LEVELS = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"] as const;

export type ReasoningLevel = (typeof REASONING_LEVELS)[number];

export function canonicalReasoningLevels(levels?: readonly string[] | null): string[] | null {
  if (!levels) return null;
  const values = new Set(levels.map((level) => level.trim().toLowerCase()).filter(Boolean));
  const normalized = REASONING_LEVELS.filter((level) => values.has(level));
  return normalized.length > 0 ? [...normalized] : null;
}

/** 规范化支持档位顺序；保留已有配置中的 persistent（不进入可选集合）。 */
export function normalizeModelReasoningLevels(levels?: readonly string[] | null): string[] | null {
  if (!levels) return null;
  const canonical = canonicalReasoningLevels(levels) ?? [];
  const persistent = levels.some((level) => level.trim().toLowerCase() === "persistent");
  const result = persistent ? [...canonical, "persistent"] : canonical;
  return result.length > 0 ? result : null;
}

export function unknownReasoningLevels(levels?: readonly string[] | null): string[] {
  if (!levels) return [];
  return [...new Set(levels
    .map((level) => level.trim().toLowerCase())
    .filter((level) => level && level !== "persistent" && !REASONING_LEVELS.includes(level as ReasoningLevel)))];
}

export function fallbackReasoningLevel(levels?: readonly string[] | null, preferred?: string | null): string | null {
  const canonical = canonicalReasoningLevels(levels);
  if (!canonical) return null;
  const normalizedPreferred = preferred?.trim().toLowerCase();
  if (normalizedPreferred && canonical.includes(normalizedPreferred)) return normalizedPreferred;
  if (canonical.includes("high")) return "high";
  return canonical[canonical.length - 1];
}

/** 模型推理配置归一化：未声明支持集（规范化后为 null）时保留合法显式默认档；声明了支持集时仅在集合内回退。 */
export function normalizeModelReasoning(
  supported?: readonly string[] | null,
  preferred?: string | null,
): { supported_reasoning_levels: string[] | null; default_reasoning_level: string | null } {
  const supportedReasoningLevels = normalizeModelReasoningLevels(supported);
  const normalizedPreferred = preferred?.trim().toLowerCase() || "";
  const explicitDefault =
    normalizedPreferred && (REASONING_LEVELS as readonly string[]).includes(normalizedPreferred)
      ? normalizedPreferred
      : null;
  const defaultReasoningLevel =
    supportedReasoningLevels === null
      ? explicitDefault
      : fallbackReasoningLevel(supportedReasoningLevels, explicitDefault);
  return { supported_reasoning_levels: supportedReasoningLevels, default_reasoning_level: defaultReasoningLevel };
}
