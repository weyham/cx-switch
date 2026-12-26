//! ChatGPT 桌面版（Codex 桌面版）聚合接入：
//! - `GET /v1/models` Codex 模型目录（`{ "models": [...] }`，按 `entry_order` 输出）；
//! - 生成 `~/.codex/halcyon-model-catalog.json`；
//! - 保注释更新 `~/.codex/config.toml`（写入前必建带时间戳备份，绝不改动 `auth.json`）。

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{
    format_aggregated_model, ResolvedConfig, HALCYON_PROVIDER_ID, PROXY_MANAGED_TOKEN,
};

pub const HALCYON_CATALOG_FILENAME: &str = "halcyon-model-catalog.json";
pub const DEFAULT_CONTEXT_WINDOW: u64 = 1_000_000;
pub const DEFAULT_REASONING_LEVEL: &str = "high";
pub const DEFAULT_REASONING_LEVELS: [&str; 3] = ["low", "medium", "high"];
pub const DEFAULT_BASE_INSTRUCTIONS: &str =
    "You are Codex, a coding agent. You and the user share the same workspace and collaborate to achieve the user's goals.";

/// `multi_agent_v2` 跨供应商已知限制（仅文档与界面提示，不在引擎层拦截）。
pub const MULTI_AGENT_V2_LIMITATION_NOTE: &str =
    "已知限制：multi_agent_v2 跨供应商子 agent 加密任务不可解密；切换供应商后，此类子任务需在原供应商完成或重新发起。";

/// 聚合模型预览项（供设置页与接入指引展示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregatedModelPreview {
    pub id: String,
    pub real_model: String,
    pub display_name: String,
    pub entry_key: String,
    pub entry_display_name: String,
    pub preset: String,
    pub context_window: u64,
}

/// 写盘结果摘要（含备份路径，便于用户核对与回滚）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopApplyResult {
    pub catalog_path: String,
    pub catalog_backup: Option<String>,
    pub config_path: Option<String>,
    pub config_backup: Option<String>,
    pub model_count: usize,
    pub config_updated: bool,
    pub multi_agent_note: String,
}

/// 收集所有启用入口下的聚合模型清单（不含任何凭据）。
pub fn preview_aggregated_models(config: &ResolvedConfig) -> Vec<AggregatedModelPreview> {
    let mut out = Vec::new();
    for route in &config.routes {
        if !route.enabled {
            continue;
        }
        for model in &route.models {
            out.push(AggregatedModelPreview {
                id: format_aggregated_model(&route.name, &model.id),
                real_model: model.id.clone(),
                display_name: model.display_label(&route.display_name),
                entry_key: route.name.clone(),
                entry_display_name: route.display_name.clone(),
                preset: route.preset.as_str().to_string(),
                context_window: model.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW),
            });
        }
    }
    out
}

fn effort_description(effort: &str) -> &'static str {
    match effort {
        "low" => "Fast responses with lighter reasoning",
        "medium" => "Balanced reasoning depth and latency",
        "high" => "Greater reasoning depth for complex problems",
        "max" | "xhigh" => "Maximum reasoning depth for the hardest problems",
        _ => "Configured reasoning effort level",
    }
}

/// 构造面向 ChatGPT 桌面版的 `halcyon-model-catalog.json` 内容。
pub fn build_model_catalog(config: &ResolvedConfig) -> Value {
    let mut models = Vec::new();
    let mut priority = 1000usize;
    for route in &config.routes {
        if !route.enabled {
            continue;
        }
        for model in &route.models {
            let slug = format_aggregated_model(&route.name, &model.id);
            let display_name = model.display_label(&route.display_name);
            let context_window = model.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW);
            let auto_compact_token_limit = context_window.saturating_mul(90) / 100;
            let levels: Vec<String> = model
                .supported_reasoning_levels
                .as_ref()
                .filter(|v| !v.is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    DEFAULT_REASONING_LEVELS
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect()
                });
            let default_effort = model
                .default_reasoning_level
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if levels.iter().any(|l| l == DEFAULT_REASONING_LEVEL) {
                        DEFAULT_REASONING_LEVEL.to_string()
                    } else {
                        levels[0].clone()
                    }
                });
            let supported_reasoning_levels: Vec<Value> = levels
                .iter()
                .map(|effort| {
                    json!({
                        "effort": effort,
                        "description": effort_description(effort),
                    })
                })
                .collect();
            let input_modalities: Vec<String> = model
                .input_modalities
                .as_ref()
                .filter(|v| !v.is_empty())
                .cloned()
                .unwrap_or_else(|| vec!["text".to_string(), "image".to_string()]);
            models.push(json!({
                "additional_speed_tiers": [],
                "auto_compact_token_limit": auto_compact_token_limit,
                "availability_nux": null,
                "base_instructions": DEFAULT_BASE_INSTRUCTIONS,
                "context_window": context_window,
                "default_reasoning_level": default_effort,
                "default_reasoning_summary": "none",
                "description": display_name,
                "display_name": display_name,
                "effective_context_window_percent": 95,
                "experimental_supported_tools": [],
                "input_modalities": input_modalities,
                "max_context_window": context_window,
                "priority": priority,
                "service_tiers": [],
                "shell_type": "shell_command",
                "slug": slug,
                "support_verbosity": false,
                "supported_in_api": true,
                "supported_reasoning_levels": supported_reasoning_levels,
                "supports_image_detail_original": false,
                "supports_parallel_tool_calls": false,
                "supports_reasoning_summaries": true,
                "supports_search_tool": false,
                "truncation_policy": {
                    "limit": 10000,
                    "mode": "bytes"
                },
                "upgrade": null,
                "use_responses_lite": false,
                "visibility": "list",
            }));
            priority += 1;
        }
    }
    json!({ "models": models })
}

fn toml_string_value(raw: &str) -> String {
    if !raw.contains('\'') && !raw.contains('\n') && !raw.contains('\r') {
        format!("'{raw}'")
    } else {
        serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".to_string())
    }
}

fn is_table_header(trimmed: &str) -> bool {
    trimmed.starts_with('[') && trimmed.ends_with(']')
}

fn is_assignment_for(trimmed: &str, key: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix(key) else {
        return false;
    };
    let rest = rest.trim_start();
    rest.starts_with('=')
}

/// 在保留用户注释、排版与其他节的前提下，更新 `~/.codex/config.toml` 的 Halcyon 供应商配置。
/// 写回前通过 `toml::from_str` 校验合法性，避免损坏用户配置。
pub fn patch_codex_config_toml(
    original: &str,
    listen: &str,
    catalog_path: &Path,
    default_model: Option<&str>,
) -> Result<String, String> {
    let eol = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let stripped = original.strip_prefix('\u{feff}').unwrap_or(original);
    let mut lines: Vec<String> = stripped.lines().map(str::to_string).collect();

    let catalog_str = catalog_path.to_string_lossy();
    let base_url = format!("http://{}/v1", listen.trim());

    let mut top_updates: Vec<(&str, String)> = vec![
        (
            "model_provider",
            format!("model_provider = \"{HALCYON_PROVIDER_ID}\""),
        ),
        (
            "model_catalog_json",
            format!("model_catalog_json = {}", toml_string_value(&catalog_str)),
        ),
    ];
    if let Some(model) = default_model.map(str::trim).filter(|s| !s.is_empty()) {
        top_updates.push(("model", format!("model = {}", toml_string_value(model))));
    }

    // 定位第一个 TOML 节头，只修改/插入顶层键。
    let first_table_idx = lines
        .iter()
        .position(|line| is_table_header(line.trim()))
        .unwrap_or(lines.len());

    let mut missing_top = Vec::new();
    for (key, new_line) in top_updates {
        if let Some(idx) = lines[..first_table_idx]
            .iter()
            .position(|l| is_assignment_for(l.trim(), key))
        {
            lines[idx] = new_line;
        } else {
            missing_top.push(new_line);
        }
    }
    if !missing_top.is_empty() {
        let insert_at = lines[..first_table_idx]
            .iter()
            .rposition(|l| !l.trim().is_empty())
            .map(|i| i + 1)
            .unwrap_or(0);
        for (offset, item) in missing_top.into_iter().enumerate() {
            lines.insert(insert_at + offset, item);
        }
    }

    // 更新或追加 `[model_providers.halcyon]` 节，绝不碰其他节（包括其他供应商、MCP、插件、项目）。
    let section_header = format!("[model_providers.{HALCYON_PROVIDER_ID}]");
    let section_lines = vec![
        section_header.clone(),
        "name = \"Codex Switch\"".to_string(),
        format!("base_url = {}", toml_string_value(&base_url)),
        "wire_api = \"responses\"".to_string(),
        "requires_openai_auth = false".to_string(),
        format!("experimental_bearer_token = \"{PROXY_MANAGED_TOKEN}\""),
    ];

    if let Some(start) = lines.iter().position(|l| l.trim() == section_header) {
        let end = lines[start + 1..]
            .iter()
            .position(|l| is_table_header(l.trim()))
            .map(|rel| start + 1 + rel)
            .unwrap_or(lines.len());
        let had_trailing_blank = end > start + 1 && lines[end - 1].trim().is_empty();
        let mut replacement = section_lines;
        if had_trailing_blank && end < lines.len() {
            replacement.push(String::new());
        }
        lines.splice(start..end, replacement);
    } else {
        if lines.last().is_some_and(|l| !l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.extend(section_lines);
    }

    let mut out = lines.join(eol);
    if !out.ends_with(eol) {
        out.push_str(eol);
    }

    // 写回前做完整 TOML 语法校验（fail closed）。
    toml::from_str::<toml::Value>(&out).map_err(|e| format!("生成的 config.toml 校验失败：{e}"))?;
    Ok(out)
}

fn timestamp_stamp() -> String {
    jiff::Zoned::now().strftime("%Y%m%d-%H%M%S").to_string()
}

fn backup_if_exists(path: &Path) -> Result<Option<PathBuf>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("文件名无效：{}", path.display()))?;
    let backup = path.with_file_name(format!("{name}.bak-{}", timestamp_stamp()));
    std::fs::copy(path, &backup).map_err(|e| {
        format!(
            "创建备份失败 {} → {}: {e}",
            path.display(),
            backup.display()
        )
    })?;
    Ok(Some(backup))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("路径无效：{}", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("创建目录失败 {}: {e}", parent.display()))?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        uuid::Uuid::new_v4()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("创建临时文件失败 {}: {e}", tmp.display()))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("写入临时文件失败 {}: {e}", tmp.display()))?;
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("替换文件失败 {}: {e}", path.display()));
    }
    Ok(())
}

/// 生成/更新 `~/.codex/halcyon-model-catalog.json`，并按需保注释更新 `config.toml`。
/// 任何原地修改前均先在原文件旁创建带时间戳备份；**绝不修改 `auth.json`**。
pub fn apply_codex_desktop_config(
    codex_home: &Path,
    config: &ResolvedConfig,
    default_model: Option<&str>,
    update_config_toml: bool,
) -> Result<DesktopApplyResult, String> {
    let catalog_path = codex_home.join(HALCYON_CATALOG_FILENAME);
    let catalog = build_model_catalog(config);
    let model_count = catalog
        .get("models")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let catalog_bytes =
        serde_json::to_vec_pretty(&catalog).map_err(|e| format!("序列化模型目录失败：{e}"))?;
    let catalog_backup = backup_if_exists(&catalog_path)?;
    write_atomic(&catalog_path, &catalog_bytes)?;

    let (config_path, config_backup, config_updated) = if update_config_toml {
        let cfg_path = codex_home.join("config.toml");
        let original = if cfg_path.exists() {
            std::fs::read_to_string(&cfg_path)
                .map_err(|e| format!("读取 {} 失败：{e}", cfg_path.display()))?
        } else {
            String::new()
        };
        let patched =
            patch_codex_config_toml(&original, &config.listen, &catalog_path, default_model)?;
        let bak = backup_if_exists(&cfg_path)?;
        write_atomic(&cfg_path, patched.as_bytes())?;
        (
            Some(cfg_path.to_string_lossy().into_owned()),
            bak.map(|p| p.to_string_lossy().into_owned()),
            true,
        )
    } else {
        (None, None, false)
    };

    Ok(DesktopApplyResult {
        catalog_path: catalog_path.to_string_lossy().into_owned(),
        catalog_backup: catalog_backup.map(|p| p.to_string_lossy().into_owned()),
        config_path,
        config_backup,
        model_count,
        config_updated,
        multi_agent_note: MULTI_AGENT_V2_LIMITATION_NOTE.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, EntryModel, Preset, UpstreamEntry};
    use std::collections::BTreeMap;

    fn sample_config() -> ResolvedConfig {
        let mut entries = BTreeMap::new();
        entries.insert(
            "kimi1".to_string(),
            UpstreamEntry {
                display_name: "Kimi 1".to_string(),
                enabled: true,
                preset: Some(Preset::Kimi),
                upstream: "https://api.kimi.com/coding/v1".to_string(),
                models: vec![EntryModel {
                    id: "kimi-k3".to_string(),
                    context_window: Some(262_144),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        entries.insert(
            "kimi2".to_string(),
            UpstreamEntry {
                display_name: "Kimi 2".to_string(),
                enabled: true,
                preset: Some(Preset::Kimi),
                upstream: "https://relay.example.invalid/v1".to_string(),
                models: vec![EntryModel {
                    id: "kimi-k3".to_string(),
                    display_name: Some("kimi-k3（备用）".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        entries.insert(
            "off".to_string(),
            UpstreamEntry {
                display_name: "Disabled".to_string(),
                enabled: false,
                preset: Some(Preset::DeepSeek),
                upstream: "https://api.deepseek.com".to_string(),
                models: vec![EntryModel {
                    id: "deepseek-flash".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        ResolvedConfig::try_from(Config {
            listen: "127.0.0.1:8788".to_string(),
            entries,
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn catalog_distinguishes_duplicate_models_and_skips_disabled() {
        let cfg = sample_config();
        let catalog = build_model_catalog(&cfg);
        assert!(catalog.get("data").is_none());
        assert!(catalog.get("object").is_none());
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["slug"], "hcy-kimi1/kimi-k3");
        assert_eq!(models[0]["display_name"], "kimi-k3（Kimi 1）");
        assert_eq!(models[0]["priority"], 1000);
        assert_eq!(models[0]["context_window"], 262_144);
        assert_eq!(models[0]["max_context_window"], 262_144);
        assert_eq!(models[0]["supports_reasoning_summaries"], true);
        assert_eq!(models[0]["supports_parallel_tool_calls"], false);
        assert!(models[0]["base_instructions"].is_string());
        assert_eq!(models[1]["slug"], "hcy-kimi2/kimi-k3");
        assert_eq!(models[1]["display_name"], "kimi-k3（备用）");
        assert_eq!(models[1]["priority"], 1001);
        assert_eq!(models[1]["context_window"], 1_000_000);
        assert_eq!(models[1]["max_context_window"], 1_000_000);
        assert_eq!(models[1]["auto_compact_token_limit"], 900_000);
        assert_eq!(models[0]["visibility"], "list");
        assert_eq!(models[0]["use_responses_lite"], false);
    }

    #[test]
    fn patch_config_toml_preserves_comments_and_other_sections_and_creates_backups() {
        let original = "\
# 顶层注释保留
personality = \"pragmatic\"
model_provider = \"openai\"
model = \"gpt-5\"

[mcp_servers.sample]
command = \"echo\"

[model_providers.other]
name = \"Other\"
base_url = \"https://other.example.invalid/v1\"
";
        let dir = crate::test_util::TempWorkDir::new("codex-cfg");
        std::fs::create_dir_all(&*dir).unwrap();
        let cfg_path = dir.join("config.toml");
        let auth_path = dir.join("auth.json");
        std::fs::write(&cfg_path, original).unwrap();
        std::fs::write(&auth_path, r#"{"auth_mode":"chatgpt"}"#).unwrap();

        let cfg = sample_config();
        let res = apply_codex_desktop_config(&dir, &cfg, Some("hcy-kimi1/kimi-k3"), true).unwrap();
        assert!(res.config_updated);
        assert!(res.config_backup.is_some());
        assert_eq!(res.model_count, 2);

        let updated = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(updated.contains("# 顶层注释保留"));
        assert!(updated.contains("personality = \"pragmatic\""));
        assert!(updated.contains("model_provider = \"halcyon\""));
        assert!(updated.contains("model = 'hcy-kimi1/kimi-k3'"));
        assert!(updated.contains("[model_providers.halcyon]"));
        assert!(updated.contains("requires_openai_auth = false"));
        assert!(updated.contains("experimental_bearer_token = \"PROXY_MANAGED\""));
        assert!(updated.contains("[mcp_servers.sample]"));
        assert!(updated.contains("[model_providers.other]"));

        // auth.json 绝不被修改
        assert_eq!(
            std::fs::read_to_string(&auth_path).unwrap(),
            r#"{"auth_mode":"chatgpt"}"#
        );

        // 幂等二次更新不会重复追加 [model_providers.halcyon]
        let second = patch_codex_config_toml(
            &updated,
            "127.0.0.1:8788",
            &dir.join(HALCYON_CATALOG_FILENAME),
            None,
        )
        .unwrap();
        assert_eq!(second.matches("[model_providers.halcyon]").count(), 1);
    }

    #[test]
    fn entry_order_drives_catalog_priority() {
        let mut entries = std::collections::BTreeMap::new();
        for (key, model) in [("alpha", "m-a"), ("beta", "m-b"), ("gamma", "m-g")] {
            entries.insert(
                key.to_string(),
                crate::config::UpstreamEntry {
                    display_name: key.to_string(),
                    enabled: true,
                    preset: Some(crate::config::Preset::Generic),
                    upstream: "https://example.invalid/v1".to_string(),
                    models: vec![crate::config::EntryModel {
                        id: model.to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            );
        }
        let resolved = ResolvedConfig::try_from(crate::config::Config {
            entries,
            entry_order: vec![
                "gamma".to_string(),
                "ghost".to_string(),
                "alpha".to_string(),
                "gamma".to_string(),
            ],
            ..Default::default()
        })
        .unwrap();

        let catalog = build_model_catalog(&resolved);
        assert!(catalog.get("data").is_none());
        assert!(catalog.get("object").is_none());
        let pairs: Vec<(&str, u64)> = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["slug"].as_str().unwrap(), m["priority"].as_u64().unwrap()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("hcy-gamma/m-g", 1000),
                ("hcy-alpha/m-a", 1001),
                ("hcy-beta/m-b", 1002),
            ]
        );
    }
}
