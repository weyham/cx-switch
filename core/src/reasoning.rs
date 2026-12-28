//! Codex 推理档位的统一定义、规范化与默认值回退。

/// Codex 认识的推理档位（由浅到深）。`persistent` 只保留在已有目录中，
/// 不作为本配置界面的可编辑档位。
pub const REASONING_LEVELS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// 未配置模型时的兼容默认集合，保持现有用户行为。
pub const DEFAULT_REASONING_LEVELS: [&str; 3] = ["low", "medium", "high"];
pub const DEFAULT_REASONING_LEVEL: &str = "high";

pub fn is_reasoning_level(value: &str) -> bool {
    REASONING_LEVELS.contains(&value)
}

/// 已有目录中允许保留但不在本界面/目录导出中供选择的档位。
pub fn is_preserved_reasoning_level(value: &str) -> bool {
    value == "persistent"
}

/// 过滤未知值、去空、去重并按 Codex 档位顺序返回。
pub fn canonical_reasoning_levels<I, S>(levels: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let candidates: Vec<String> = levels
        .into_iter()
        .map(|level| level.as_ref().trim().to_ascii_lowercase())
        .filter(|level| !level.is_empty())
        .collect();
    REASONING_LEVELS
        .iter()
        .filter(|level| candidates.iter().any(|candidate| candidate == *level))
        .map(|level| (*level).to_string())
        .collect()
}

/// 返回需要用户修正的未知档位（去重，保持首次出现顺序）。
pub fn unknown_reasoning_levels<I, S>(levels: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut unknown = Vec::new();
    for level in levels {
        let normalized = level.as_ref().trim().to_ascii_lowercase();
        if !normalized.is_empty()
            && !is_reasoning_level(&normalized)
            && !is_preserved_reasoning_level(&normalized)
            && !unknown.contains(&normalized)
        {
            unknown.push(normalized);
        }
    }
    unknown
}

/// 显式默认档位必须仍被支持；否则保持 `high`，再回退到最高已声明档位。
pub fn default_reasoning_level(levels: &[String], explicit: Option<&str>) -> Option<String> {
    let explicit = explicit
        .map(|level| level.trim().to_ascii_lowercase())
        .filter(|level| !level.is_empty());
    if let Some(explicit) = explicit.filter(|level| levels.iter().any(|l| l == level)) {
        return Some(explicit);
    }
    if levels.iter().any(|level| level == DEFAULT_REASONING_LEVEL) {
        return Some(DEFAULT_REASONING_LEVEL.to_string());
    }
    levels.last().cloned()
}

pub fn description(effort: &str) -> &'static str {
    match effort {
        "none" => "Disable reasoning",
        "minimal" => "Minimal reasoning for the fastest responses",
        "low" => "Fast responses with lighter reasoning",
        "medium" => "Balanced reasoning depth and latency",
        "high" => "Greater reasoning depth for complex problems",
        "xhigh" | "max" => "Maximum reasoning depth for the hardest problems",
        "ultra" => "Maximum available reasoning depth",
        "persistent" => "Persistent reasoning",
        _ => "Configured reasoning effort level",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_levels_filter_order_and_dedup() {
        let levels =
            canonical_reasoning_levels([" max ", "low", "bogus", "high", "low", "none", "minimal"]);
        assert_eq!(levels, ["none", "minimal", "low", "high", "max"]);
        assert_eq!(
            unknown_reasoning_levels(["bogus", "HIGH", "bogus"]),
            ["bogus"]
        );
        assert_eq!(
            unknown_reasoning_levels(["persistent"]),
            Vec::<String>::new()
        );
        assert_eq!(canonical_reasoning_levels(["persistent", "low"]), ["low"]);
    }

    #[test]
    fn default_is_explicit_then_high_then_highest_supported() {
        let levels = canonical_reasoning_levels(["none", "low", "max"]);
        assert_eq!(
            default_reasoning_level(&levels, Some("max")),
            Some("max".into())
        );
        assert_eq!(default_reasoning_level(&levels, None), Some("max".into()));
        let levels = canonical_reasoning_levels(["low", "medium", "high", "max"]);
        assert_eq!(default_reasoning_level(&levels, None), Some("high".into()));
        assert_eq!(
            default_reasoning_level(&levels, Some("minimal")),
            Some("high".into())
        );
        assert_eq!(default_reasoning_level(&[], None), None);
        assert_eq!(
            default_reasoning_level(&canonical_reasoning_levels(["none"]), Some("high")),
            Some("none".to_string())
        );
        assert_eq!(
            default_reasoning_level(&levels, Some(" HIGH ")),
            Some("high".to_string())
        );
    }
}
