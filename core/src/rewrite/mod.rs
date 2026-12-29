//! 请求体改写规则（与 Python 版 rewrite.py 一一对应，完整规则见 docs/design.md）。
//!
//! 纯函数式条目改写，不涉及网络与文件 IO，便于单元测试。

pub mod compat;
mod images;
mod items;

pub use compat::RewriteOptions;
pub use images::{is_image_output, slim_image_output, slim_image_output_parts};
pub use items::{
    agent_message_to_message, detect_tool_round_issues, is_agent_message, is_empty_reasoning,
    is_empty_text_message, is_legacy_web_search, is_orphan_injected_output, orphan_to_user_message,
    output_parts, output_text, provenance_header, rewrite_input_items_with_options,
    source_thread_id, stable_id, strip_empty_text_parts, strip_unverifiable_encrypted_content,
    strip_unverifiable_encrypted_content_with_opaque, synthetic_aborted_output,
    web_search_normalized_items, web_search_note_message, ToolRoundFix,
};

use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// 一次改写的结果摘要，用于日志与 /health 计数。
#[derive(Debug, Default, Clone)]
pub struct RewriteReport {
    pub orphan_outputs: u32,
    pub tool_rounds_repaired: u32,
    /// 工具名为空的 `function_call` 及其可归属输出被转为普通说明消息的条数。
    pub empty_function_names_normalized: u32,
    pub empty_messages_dropped: u32,
    /// 混合内容消息或工具输出中剔除的空文本分片数（保留其余分片与工具配对）。
    pub empty_parts_stripped: u32,
    pub empty_reasoning_dropped: u32,
    pub web_search_noted: u32,
    pub web_search_dropped: u32,
    pub web_search_normalized: u32,
    /// 多智能体 agent_message 归一为 assistant message 的条数。
    pub agent_messages_normalized: u32,
    /// 超大图片条目被瘦身（base64 → 占位文本）的条数。
    pub images_slimmed: u32,
    /// 跨 provider 回放时不可验证的加密 reasoning 参考被剥离的条数。
    pub unverifiable_encrypted_content_stripped: u32,
    /// 多图片工具结果被转成纯文本的条数。
    pub image_tool_results_text_only: u32,
    pub notes: Vec<String>,
}

impl RewriteReport {
    pub fn changed(&self) -> bool {
        self.orphan_outputs > 0
            || self.tool_rounds_repaired > 0
            || self.empty_function_names_normalized > 0
            || self.empty_messages_dropped > 0
            || self.empty_parts_stripped > 0
            || self.empty_reasoning_dropped > 0
            || self.web_search_noted > 0
            || self.web_search_dropped > 0
            || self.web_search_normalized > 0
            || self.agent_messages_normalized > 0
            || self.images_slimmed > 0
            || self.unverifiable_encrypted_content_stripped > 0
            || self.image_tool_results_text_only > 0
    }
}

/// 可用模型表（从 Codex `config.toml` 引用的模型目录文件提取 slug 列表）。
#[derive(Debug, Clone, Default)]
pub struct ModelInfo {
    /// 当前默认模型（`~/.codex/config.toml` 的 `model` 字段）。
    pub default_model: String,
    /// 当前默认 provider（`~/.codex/config.toml` 的 `model_provider` 字段）。
    pub default_provider: String,
    /// 当前目录中所有可用模型的 slug 集合。
    pub available_models: HashSet<String>,
}

/// 仅读取模型相关配置，避免把其他表下的同名字段当成全局设置。
#[derive(serde::Deserialize, Default, PartialEq, Eq, Debug, Clone)]
struct ModelSettings {
    model: Option<String>,
    model_provider: Option<String>,
    model_catalog_json: Option<String>,
}

#[derive(serde::Deserialize)]
struct ModelConfig {
    model: Option<String>,
    model_provider: Option<String>,
    model_catalog_json: Option<String>,
    profile: Option<String>,
    #[serde(default)]
    profiles: HashMap<String, ModelSettings>,
}

impl ModelSettings {
    fn load(home: &std::path::Path) -> Option<Self> {
        let bytes = crate::config::read_bounded_bytes(
            &home.join("config.toml"),
            crate::config::MAX_CONFIG_FILE_BYTES,
        )?;
        let text = std::str::from_utf8(&bytes).ok()?;
        Self::from_toml_str(text)
    }

    fn from_toml_str(text: &str) -> Option<Self> {
        let config: ModelConfig = toml::from_str(text.trim_start_matches('\u{feff}')).ok()?;
        let mut settings = ModelSettings {
            model: config.model,
            model_provider: config.model_provider,
            model_catalog_json: config.model_catalog_json,
        };
        if let Some(profile) = config.profile {
            let overrides = config.profiles.get(&profile)?;
            settings.model = overrides.model.clone().or(settings.model);
            settings.model_provider = overrides.model_provider.clone().or(settings.model_provider);
            settings.model_catalog_json = overrides
                .model_catalog_json
                .clone()
                .or(settings.model_catalog_json);
        }
        Some(settings)
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

/// 已成功完成有界读取的可选文件内容指纹：`None` 仅表示确认缺失（NotFound），与存在文件内容哈希区分。
fn optional_content_hash(bytes: Option<&[u8]>) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    match bytes {
        Some(bytes) => {
            let mut hasher = Sha256::new();
            hasher.update(b"present\0");
            hasher.update(bytes);
            hasher.finalize().into()
        }
        None => Sha256::digest(b"missing\0").into(),
    }
}

#[derive(Debug)]
struct CachedModelInfo {
    settings: ModelSettings,
    /// `None` 表示未配置目录文件路径；`Some` 为目录文件的内容哈希或缺失标记哈希。
    catalog_hash: Option<[u8; 32]>,
    /// 仅 openai 默认 provider 时跟踪 `models_cache.json`（内容哈希或缺失标记哈希）。
    models_cache_hash: Option<[u8; 32]>,
    config_hash: [u8; 32],
    info: ModelInfo,
}

/// 缓存 `ModelInfo`：按 SHA-256 内容指纹判断 `config.toml`、目录文件与 `models_cache.json` 是否变化。
/// 内容未变时直接返回缓存，不重解析 TOML/JSON；`config.toml` 或任一已配置可选文件超限/读取失败时 fail closed 返回 `None`。
#[derive(Debug)]
pub struct ModelInfoCache {
    codex_home: std::path::PathBuf,
    inner: std::sync::Mutex<Option<CachedModelInfo>>,
}

impl ModelInfoCache {
    pub fn new(codex_home: std::path::PathBuf) -> Self {
        Self {
            codex_home,
            inner: std::sync::Mutex::new(None),
        }
    }

    pub fn get(&self) -> Option<ModelInfo> {
        let cfg_path = self.codex_home.join("config.toml");
        let cfg_bytes =
            crate::config::read_bounded_bytes(&cfg_path, crate::config::MAX_CONFIG_FILE_BYTES)?;
        let cfg_hash = sha256_bytes(&cfg_bytes);

        let read_catalog = |rel: Option<&str>| -> Option<Option<Vec<u8>>> {
            match rel {
                Some(rel) => crate::config::read_bounded_optional_bytes(
                    &self.codex_home.join(rel),
                    crate::config::MAX_OPTIONAL_MODEL_JSON_BYTES,
                )
                .ok(),
                None => Some(None),
            }
        };
        let read_mc = |provider: &str| -> Option<Option<Vec<u8>>> {
            if provider == "openai" {
                crate::config::read_bounded_optional_bytes(
                    &self.codex_home.join("models_cache.json"),
                    crate::config::MAX_OPTIONAL_MODEL_JSON_BYTES,
                )
                .ok()
            } else {
                Some(None)
            }
        };

        let hit_hint = {
            let guard = self.inner.lock().unwrap();
            guard.as_ref().and_then(|cache| {
                (cache.config_hash == cfg_hash).then(|| {
                    (
                        cache.settings.model_catalog_json.clone(),
                        cache.info.default_provider.clone(),
                    )
                })
            })
        };
        if let Some((rel, provider)) = hit_hint {
            // 任一已配置可选文件超限或读取失败：外层 None 直接 fail closed，绝不回退返回旧缓存。
            let cat_bytes = read_catalog(rel.as_deref())?;
            let mc_bytes = read_mc(&provider)?;
            let cat_hash = rel
                .as_deref()
                .map(|_| optional_content_hash(cat_bytes.as_deref()));
            let mc_hash =
                (provider == "openai").then(|| optional_content_hash(mc_bytes.as_deref()));
            let guard = self.inner.lock().unwrap();
            if let Some(cache) = guard.as_ref() {
                if cache.config_hash == cfg_hash
                    && cache.catalog_hash == cat_hash
                    && cache.models_cache_hash == mc_hash
                {
                    return Some(cache.info.clone());
                }
            }
        }

        // 未命中：解析已读取的 config 字节，并用同一份目录 / models_cache 字节计算哈希与解析模型。
        let settings = ModelSettings::from_toml_str(std::str::from_utf8(&cfg_bytes).ok()?)?;
        let cat_bytes = read_catalog(settings.model_catalog_json.as_deref())?;
        let default_provider = settings
            .model_provider
            .as_deref()
            .unwrap_or("openai")
            .trim()
            .to_string();
        let mc_bytes = read_mc(&default_provider)?;
        let catalog_hash = settings
            .model_catalog_json
            .as_deref()
            .map(|_| optional_content_hash(cat_bytes.as_deref()));
        let models_cache_hash =
            (default_provider == "openai").then(|| optional_content_hash(mc_bytes.as_deref()));
        let info = ModelInfo::from_settings_and_files(
            &settings,
            cat_bytes.as_deref(),
            mc_bytes.as_deref(),
        )?;
        *self.inner.lock().unwrap() = Some(CachedModelInfo {
            settings,
            catalog_hash,
            models_cache_hash,
            config_hash: cfg_hash,
            info: info.clone(),
        });
        Some(info)
    }
}

#[cfg(test)]
thread_local! {
    static TEST_MODEL_INFO_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_test_model_info_builds() {
    TEST_MODEL_INFO_BUILDS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn test_model_info_builds() -> usize {
    TEST_MODEL_INFO_BUILDS.with(std::cell::Cell::get)
}

impl ModelInfo {
    pub fn load(codex_home: &std::path::Path) -> Option<Self> {
        let settings = ModelSettings::load(codex_home)?;
        let cat_bytes = match settings.model_catalog_json.as_deref() {
            Some(rel) => crate::config::read_bounded_optional_bytes(
                &codex_home.join(rel),
                crate::config::MAX_OPTIONAL_MODEL_JSON_BYTES,
            )
            .ok()?,
            None => None,
        };
        let provider = settings
            .model_provider
            .as_deref()
            .unwrap_or("openai")
            .trim();
        let mc_bytes = if provider == "openai" {
            crate::config::read_bounded_optional_bytes(
                &codex_home.join("models_cache.json"),
                crate::config::MAX_OPTIONAL_MODEL_JSON_BYTES,
            )
            .ok()?
        } else {
            None
        };
        Self::from_settings_and_files(&settings, cat_bytes.as_deref(), mc_bytes.as_deref())
    }

    /// 加载模型信息，并在 `default_provider == "halcyon"` 时并入当前已启用入口的聚合模型。
    pub fn load_with_routes(
        codex_home: &std::path::Path,
        halcyon_routes: &[crate::config::Route],
    ) -> Option<Self> {
        let mut info = Self::load(codex_home)?;
        // halcyon 可用聚合模型以当前启用路由为准：剔除目录文件/默认模型中的陈旧 hcy-* 残留，
        // 并始终合入已启用路由模型，即使全局默认 provider 已切到 openai 等其他提供商。
        info.available_models
            .retain(|m| !m.starts_with(crate::config::AGGREGATED_PREFIX));
        info.merge_available_models(crate::config::enabled_aggregated_model_ids(halcyon_routes));
        Some(info)
    }

    /// 将动态可用模型列表并入 `available_models`（去重且忽略空白项）。
    pub fn merge_available_models<I, S>(&mut self, models: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for raw in models {
            let trimmed = raw.into().trim().to_string();
            if !trimmed.is_empty() {
                self.available_models.insert(trimmed);
            }
        }
    }

    /// 从已读取的字节切片构建 `ModelInfo`：目录与 `models_cache` 的内容哈希与解析复用同一字节，
    /// 调用方负责有界读取（超限在调用方已 fail closed），不在此处无界读文件。
    fn from_settings_and_files(
        settings: &ModelSettings,
        catalog_bytes: Option<&[u8]>,
        models_cache_bytes: Option<&[u8]>,
    ) -> Option<Self> {
        #[cfg(test)]
        TEST_MODEL_INFO_BUILDS.with(|c| c.set(c.get() + 1));
        let default_model = settings.model.as_deref()?.trim().to_string();
        let default_provider = settings
            .model_provider
            .as_deref()
            .unwrap_or("openai")
            .trim()
            .to_string();
        if default_model.is_empty() || default_provider.is_empty() {
            return None;
        }
        let mut available = HashSet::new();
        if let Some(catalog_bytes) = catalog_bytes {
            if let Ok(catalog) = serde_json::from_slice::<serde_json::Value>(catalog_bytes) {
                if let Some(models) = catalog.get("models").and_then(Value::as_array) {
                    for model in models {
                        if let Some(slug) = model.get("slug").and_then(Value::as_str) {
                            available.insert(slug.to_string());
                        }
                    }
                }
            }
        }
        if crate::config::is_provider_model_compatible(&default_provider, &default_model) {
            available.insert(default_model.clone());
        }
        let mut info = Self {
            default_model,
            default_provider,
            available_models: available,
        };
        if info.default_provider == "openai" {
            if let Some(mc_bytes) = models_cache_bytes {
                info.merge_available_models(crate::migration::models_cache_candidates_from_bytes(
                    mc_bytes, "openai",
                ));
            }
        }
        Some(info)
    }
}

/// 基于统一 [`RewriteOptions`] 的请求体改写（由入口 `preset` + `compat` 覆盖驱动）。
pub fn rewrite_request_body_with_options(
    body: &Value,
    options: &RewriteOptions,
) -> (Value, RewriteReport) {
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return (body.clone(), RewriteReport::default());
    };
    let (rewritten, mut report) = rewrite_input_items_with_options(
        items,
        &options.web_search,
        options.web_search_note_max,
        options.include_header,
        options.strip_encrypted_reasoning,
    );
    let rewritten = images::slim_oversized_images(
        rewritten,
        &mut report,
        options.image_slim_keep_recent,
        options.image_slim_threshold_bytes,
        options.raw_body_bytes,
    );
    let rewritten =
        images::apply_multi_image_tool_mode(rewritten, options.multi_image_tool_mode, &mut report);
    if !report.changed() {
        return (body.clone(), report);
    }
    let mut new_body = body.clone();
    new_body["input"] = Value::Array(rewritten);
    (new_body, report)
}

#[cfg(test)]
mod tests {
    use super::images::slim_oversized_images;
    use super::*;
    use serde_json::json;

    const DELEGATION_OUTPUT: &str = "<codex_delegation>\n  <source_thread_id>01a0abcd-0000-7000-8000-000000000000</source_thread_id>\n  <input>补齐并合并 WorkBuddy Agent 的安装适配。</input>\n</codex_delegation>";

    fn orphan() -> Value {
        json!({
            "type": "function_call_output",
            "id": "fco_01a0cdef-0000-7000-8000-000000000001",
            "name": "send_message_to_thread",
            "namespace": "codex_app",
            "output": DELEGATION_OUTPUT,
            "internal_chat_message_metadata_passthrough": {"turn_id": "01a0cdef"},
        })
    }

    /// 多智能体 agent_message 的真实落盘形态。
    fn agent_message() -> Value {
        json!({
            "type": "agent_message",
            "id": "amsg_01a111ea-747c-71b1-8eba-c16316a6faa0",
            "author": "/root/velopack_ci_audit",
            "recipient": "/root",
            "content": [{
                "type": "input_text",
                "text": "Message Type: FINAL_ANSWER\nTask name: /root\nPayload:\n完成"
            }],
            "internal_chat_message_metadata_passthrough": {"turn_id": "x"}
        })
    }

    #[test]
    fn agent_message_normalizes_to_assistant_message() {
        let item = agent_message();
        assert!(is_agent_message(&item));
        let converted = agent_message_to_message(&item);
        assert_eq!(converted["type"], "message");
        assert_eq!(converted["role"], "assistant");
        assert_eq!(converted["content"][0]["type"], "output_text");
        assert_eq!(
            converted["content"][0]["text"].as_str().unwrap(),
            "Message Type: FINAL_ANSWER\nTask name: /root\nPayload:\n完成",
            "正文必须逐字保留"
        );

        let (out, report) = rewrite_input_items_with_options(&[item], "note", 100, false, false);
        assert_eq!(report.agent_messages_normalized, 1);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["type"], "message");
        assert_eq!(out[0]["role"], "assistant");
    }

    fn legacy_search() -> Value {
        json!({
            "type": "web_search_call",
            "id": "ws_abc",
            "status": "completed",
            "action": {"type": "search", "query": "sprite-anim 现状"},
        })
    }

    fn paired_call() -> Value {
        json!({"type": "function_call", "call_id": "call_1", "name": "exec_command", "arguments": "{}"})
    }

    fn paired_output() -> Value {
        json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"})
    }

    fn plain_message() -> Value {
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]})
    }

    fn body(items: Vec<Value>) -> Value {
        json!({"model": "deepseek-flash", "store": false, "input": items})
    }

    fn rewrite_request_body(
        body: &Value,
        web_search: &str,
        web_search_note_max: usize,
        include_header: bool,
        image_slim_threshold_bytes: usize,
        image_slim_keep_recent: usize,
    ) -> (Value, RewriteReport) {
        rewrite_request_body_with_options(
            body,
            &RewriteOptions {
                web_search: web_search.to_string(),
                web_search_note_max,
                include_header,
                image_slim_threshold_bytes,
                image_slim_keep_recent,
                multi_image_tool_mode: crate::config::ImageMultiToolMode::Passthrough,
                strip_encrypted_reasoning: false,
                raw_body_bytes: None,
            },
        )
    }

    fn rewrite_request_body_with_kimi_compat(
        body: &Value,
        web_search: &str,
        web_search_note_max: usize,
        include_header: bool,
        image_slim_threshold_bytes: usize,
        image_slim_keep_recent: usize,
        textify_images: bool,
    ) -> (Value, RewriteReport) {
        rewrite_request_body_with_options(
            body,
            &RewriteOptions {
                web_search: web_search.to_string(),
                web_search_note_max,
                include_header,
                image_slim_threshold_bytes,
                image_slim_keep_recent,
                multi_image_tool_mode: if textify_images {
                    crate::config::ImageMultiToolMode::TextifyAll
                } else {
                    crate::config::ImageMultiToolMode::Passthrough
                },
                strip_encrypted_reasoning: false,
                raw_body_bytes: None,
            },
        )
    }

    #[test]
    fn orphan_detection() {
        assert!(is_orphan_injected_output(&orphan()));
        assert!(!is_orphan_injected_output(&paired_output()));
        assert!(!is_orphan_injected_output(&plain_message()));
        assert!(!is_orphan_injected_output(&json!("not-a-dict")));
    }

    #[test]
    fn orphan_to_user_message_keeps_text_and_adds_header() {
        let message = orphan_to_user_message(&orphan(), true);
        assert_eq!(message["type"], "message");
        assert_eq!(message["role"], "user");
        assert!(message["id"].as_str().unwrap().starts_with("msg_"));

        let header = message["content"][0]["text"].as_str().unwrap();
        let body = message["content"][1]["text"].as_str().unwrap();
        assert!(
            header.starts_with("[跨任务消息 · via=send_message_to_thread · namespace=codex_app")
        );
        assert!(header.contains("source_thread=01a0abcd-0000-7000-8000-000000000000"));
        assert!(header.contains("link=codex://threads/01a0abcd-0000-7000-8000-000000000000"));
        assert_eq!(body, DELEGATION_OUTPUT);
        assert_eq!(
            message["internal_chat_message_metadata_passthrough"],
            json!({"turn_id": "01a0cdef"})
        );
    }

    #[test]
    fn orphan_output_as_content_parts_is_preserved() {
        let mut item = orphan();
        item["output"] = json!([
            {"type": "input_text", "text": "hello"},
            {"type": "input_image", "image_url": "data:x"},
        ]);
        let message = orphan_to_user_message(&item, true);
        assert_eq!(message["content"][0]["type"], "input_text");
        assert_eq!(
            message["content"][1],
            json!({"type": "input_text", "text": "hello"})
        );
        assert_eq!(message["content"][2]["type"], "input_image");
    }

    #[test]
    fn reasoning_between_call_and_output_is_moved_after_output() {
        let call = paired_call();
        let reasoning = json!({
            "type": "reasoning",
            "id": "rs_interleaved",
            "summary": [{"type": "summary_text", "text": "thinking"}],
        });
        let output = paired_output();
        let (new_body, report) = rewrite_request_body(
            &body(vec![call.clone(), reasoning.clone(), output.clone()]),
            "note",
            20,
            true,
            usize::MAX,
            0,
        );

        assert_eq!(report.tool_rounds_repaired, 1);
        assert_eq!(new_body["input"][0], call);
        assert_eq!(new_body["input"][1], output);
        assert_eq!(new_body["input"][2], reasoning);
    }

    #[test]
    fn orphan_between_call_and_output_is_moved_after_output() {
        let call = paired_call();
        let output = paired_output();
        let (new_body, report) = rewrite_request_body(
            &body(vec![call.clone(), orphan(), output.clone()]),
            "note",
            20,
            true,
            usize::MAX,
            0,
        );

        assert_eq!(report.orphan_outputs, 1);
        assert_eq!(report.tool_rounds_repaired, 1);
        assert_eq!(new_body["input"][0], call);
        assert_eq!(new_body["input"][1], output);
        assert_eq!(new_body["input"][2]["role"], "user");
    }

    #[test]
    fn missing_tool_output_gets_synthetic_aborted_result() {
        let call = paired_call();
        let message = plain_message();
        let (new_body, report) = rewrite_request_body(
            &body(vec![call.clone(), message.clone()]),
            "note",
            20,
            true,
            usize::MAX,
            0,
        );

        assert_eq!(report.tool_rounds_repaired, 1);
        assert_eq!(new_body["input"][0], call);
        assert_eq!(new_body["input"][1]["type"], "function_call_output");
        assert_eq!(new_body["input"][1]["call_id"], "call_1");
        assert_eq!(new_body["input"][1]["output"], "aborted");
        assert_eq!(new_body["input"][2], message);
    }

    #[test]
    fn normal_parallel_tool_calls_are_not_reordered() {
        let call_a =
            json!({"type": "function_call", "call_id": "call_a", "name": "a", "arguments": "{}"});
        let call_b =
            json!({"type": "function_call", "call_id": "call_b", "name": "b", "arguments": "{}"});
        let output_a = json!({"type": "function_call_output", "call_id": "call_a", "output": "a"});
        let output_b = json!({"type": "function_call_output", "call_id": "call_b", "output": "b"});
        let items = vec![call_a, call_b, output_a, output_b];
        let (new_body, report) =
            rewrite_request_body(&body(items.clone()), "note", 20, true, usize::MAX, 0);

        assert_eq!(report.tool_rounds_repaired, 0);
        assert_eq!(new_body["input"], json!(items));
    }

    fn empty_assistant_message() -> Value {
        json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": ""}],
        })
    }

    fn empty_encrypted_reasoning() -> Value {
        json!({
            "type": "reasoning",
            "id": "rs_encrypted",
            "content": [],
            "encrypted_content": "ciphertext-blob",
        })
    }

    #[test]
    fn empty_reasoning_is_dropped() {
        let keep = plain_message();
        let (new_body, report) = rewrite_request_body(
            &body(vec![keep.clone(), empty_encrypted_reasoning()]),
            "note",
            20,
            true,
            usize::MAX,
            0,
        );
        assert_eq!(report.empty_reasoning_dropped, 1);
        assert_eq!(new_body["input"], json!([keep]));
    }

    #[test]
    fn unverifiable_uuid_encrypted_content_is_stripped_when_plaintext_exists() {
        let rs = json!({
            "type": "reasoning",
            "id": "rs_provider_ref",
            "summary": [],
            "content": [{"type": "reasoning_text", "text": "The user switched models."}],
            "encrypted_content": "3c913153-0499-4906-9449-d105b18d35f7-0",
        });
        let (new_body, report) =
            rewrite_request_body(&body(vec![rs.clone()]), "note", 20, true, usize::MAX, 0);

        assert_eq!(report.unverifiable_encrypted_content_stripped, 1);
        assert_eq!(new_body["input"][0]["id"], "rs_provider_ref");
        assert_eq!(
            new_body["input"][0]["content"][0]["text"],
            "The user switched models."
        );
        assert!(new_body["input"][0].get("encrypted_content").is_none());
    }

    #[test]
    fn opaque_provider_encrypted_content_is_preserved() {
        let rs = json!({
            "type": "reasoning",
            "id": "rs_opaque",
            "summary": [{"type": "summary_text", "text": "thinking"}],
            "encrypted_content": "gAAAAABmQ0PlexampleOpaqueEncryptedBlobNotAUuidReference",
        });
        let (new_body, report) =
            rewrite_request_body(&body(vec![rs.clone()]), "note", 20, true, usize::MAX, 0);

        assert_eq!(report.unverifiable_encrypted_content_stripped, 0);
        assert_eq!(new_body["input"], json!([rs]));
    }

    fn view_image_round() -> Vec<Value> {
        vec![
            json!({
                "type": "function_call",
                "call_id": "view_image_25_e183d362",
                "name": "view_image",
                "arguments": "{}",
            }),
            json!({
                "type": "function_call_output",
                "id": "fco_view_image_25",
                "call_id": "view_image_25_e183d362",
                "output": [{
                    "type": "input_image",
                    "image_url": "data:image/png;base64,AAAA",
                }],
            }),
        ]
    }

    #[test]
    fn kimi_single_image_tool_output_is_preserved() {
        let (new_body, report) = rewrite_request_body_with_kimi_compat(
            &body(view_image_round()),
            "note",
            20,
            true,
            usize::MAX,
            0,
            true,
        );
        assert_eq!(report.image_tool_results_text_only, 0);
        let input = new_body["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert_eq!(input[1]["type"], "function_call_output");
        assert_eq!(input[1]["call_id"], "view_image_25_e183d362");
        assert_eq!(input[1]["output"][0]["type"], "input_image");
    }

    #[test]
    fn default_image_tool_output_shape_is_preserved() {
        let (new_body, report) =
            rewrite_request_body(&body(view_image_round()), "note", 20, true, usize::MAX, 0);
        assert_eq!(report.image_tool_results_text_only, 0);
        assert_eq!(new_body["input"][1]["output"][0]["type"], "input_image");
    }

    #[test]
    fn kimi_five_view_images_become_ordered_text_tool_results() {
        let mut items = Vec::new();
        for i in 25..=29 {
            items.push(json!({
                "type": "function_call",
                "call_id": format!("view_image_{i}_test"),
                "name": "view_image",
                "arguments": "{}",
            }));
        }
        for i in 25..=29 {
            items.push(json!({
                "type": "function_call_output",
                "id": format!("fco_{i}"),
                "call_id": format!("view_image_{i}_test"),
                "output": [{
                    "type": "input_image",
                    "image_url": format!("data:image/png;base64,{i}"),
                }],
            }));
            items.push(json!({
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": "tool metadata"}],
            }));
        }
        let (new_body, report) = rewrite_request_body_with_kimi_compat(
            &body(items),
            "note",
            20,
            true,
            usize::MAX,
            0,
            true,
        );
        assert_eq!(report.image_tool_results_text_only, 5);
        let input = new_body["input"].as_array().unwrap();
        for (offset, i) in (25..=29).enumerate() {
            assert_eq!(input[offset]["type"], "function_call");
            assert_eq!(input[offset]["call_id"], format!("view_image_{i}_test"));
            assert_eq!(input[offset + 5]["type"], "function_call_output");
            assert_eq!(input[offset + 5]["call_id"], format!("view_image_{i}_test"));
        }
        let tool_results: Vec<&Value> = input
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .collect();
        assert_eq!(tool_results.len(), 5);
        assert!(tool_results.iter().all(|item| {
            item["output"]
                .as_array()
                .is_some_and(|parts| parts.iter().all(|part| part["type"] == "input_text"))
        }));
        assert!(!new_body.to_string().contains("input_image"));

        let (_, second_report) =
            rewrite_request_body_with_kimi_compat(&new_body, "note", 20, true, usize::MAX, 0, true);
        assert_eq!(second_report.image_tool_results_text_only, 0);
    }

    #[test]
    fn reasoning_with_text_is_kept() {
        let rs = json!({
            "type": "reasoning",
            "id": "rs_1",
            "content": [{"type": "reasoning_text", "text": "thinking"}],
        });
        let (new_body, report) =
            rewrite_request_body(&body(vec![rs.clone()]), "note", 20, true, usize::MAX, 0);
        assert_eq!(report.empty_reasoning_dropped, 0);
        assert!(!report.changed());
        assert_eq!(new_body["input"], json!([rs]));
    }

    #[test]
    fn reasoning_with_summary_only_is_kept() {
        let rs = json!({
            "type": "reasoning",
            "id": "rs_2",
            "summary": [{"type": "summary_text", "text": "summary"}],
        });
        let (new_body, report) =
            rewrite_request_body(&body(vec![rs.clone()]), "note", 20, true, usize::MAX, 0);
        assert_eq!(report.empty_reasoning_dropped, 0);
        assert!(!report.changed());
        assert_eq!(new_body["input"], json!([rs]));
    }

    #[test]
    fn provider_uses_active_profile_then_root_then_openai() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cache = ModelInfoCache::new(dir.path().to_path_buf());
        std::fs::write(
            &path,
            "model='demo'\n[profiles.other]\nmodel_provider='custom'",
        )
        .unwrap();
        assert_eq!(cache.get().unwrap().default_provider, "openai");
        for provider in ["custom", "second"] {
            std::fs::write(
                &path,
                format!("model='m'\nmodel_provider='{provider}' # comment"),
            )
            .unwrap();
            assert_eq!(cache.get().unwrap().default_provider, provider);
        }
        std::fs::write(
            &path,
            "model='demo'\nprofile='work'\n[profiles.work]\nmodel_provider='lab'",
        )
        .unwrap();
        assert_eq!(cache.get().unwrap().default_provider, "lab");
        for invalid in [
            "model='m'\nmodel_provider='",
            "model='m'\nmodel_provider=''",
            "model='m'\nprofile='missing'",
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(cache.get().is_none());
        }
    }

    #[test]
    fn model_info_loads_catalog_from_codex_config() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            r#"model = "glm-5.3"
model_catalog_json = "models.json"
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("models.json"),
            r#"{"models":[{"slug":"glm-5.3-flash"}]}"#,
        )
        .unwrap();

        let info = ModelInfo::load(dir.path()).unwrap();
        assert_eq!(info.default_model, "glm-5.3");
        assert_eq!(
            info.available_models,
            HashSet::from(["glm-5.3".to_string(), "glm-5.3-flash".to_string()])
        );
    }

    #[test]
    fn model_info_missing_catalog_falls_back_to_default_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            r#"model = "glm-5.3"
model_catalog_json = "missing.json"
"#,
        )
        .unwrap();

        let info = ModelInfo::load(dir.path()).unwrap();
        assert_eq!(info.default_model, "glm-5.3");
        assert_eq!(
            info.available_models,
            HashSet::from(["glm-5.3".to_string()])
        );
    }

    #[test]
    fn model_info_without_catalog_ref_ignores_legacy_catalog_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), r#"model = "glm-5.3""#).unwrap();
        std::fs::write(
            dir.path().join("cc-switch-model-catalog.json"),
            r#"{"models":[{"slug":"glm-5.3-flash"}]}"#,
        )
        .unwrap();

        let info = ModelInfo::load(dir.path()).unwrap();
        assert_eq!(
            info.available_models,
            HashSet::from(["glm-5.3".to_string()]),
            "未显式引用目录时不得隐式绑定 CCS 文件名"
        );
    }

    #[test]
    fn model_info_load_with_routes_merges_enabled_aggregated_models_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\nmodel_catalog_json = \"catalog.json\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("catalog.json"),
            r#"{"models":[{"slug":"hcy-kimi2/stale-removed"}]}"#,
        )
        .unwrap();
        let mk_route = |name: &str, enabled: bool, model: &str| crate::config::Route {
            name: name.to_string(),
            display_name: name.to_string(),
            enabled,
            preset: crate::config::Preset::Generic,
            upstream: "https://example.invalid/v1".to_string(),
            models: vec![crate::config::EntryModel {
                id: model.to_string(),
                ..Default::default()
            }],
            web_search: "note".to_string(),
            web_search_note_max: 20,
            balance: None,
            compat: crate::config::EffectiveCompat::default(),
            keys: Vec::new(),
            keys_explicit: false,
        };
        let routes = vec![
            mk_route("kimi", true, "k3.2-flash"),
            mk_route("disabled_ep", false, "legacy-m"),
        ];
        let info = ModelInfo::load_with_routes(dir.path(), &routes).unwrap();
        assert_eq!(info.default_provider, "openai");
        assert!(info.available_models.contains("hcy-kimi/k3.2-flash"));
        assert!(
            !info.available_models.contains("hcy-disabled_ep/legacy-m"),
            "停用入口模型不得并入 available_models"
        );
        assert!(
            !info.available_models.contains("hcy-kimi2/stale-removed"),
            "目录文件残留的已删除入口模型不得保留在 halcyon 可用集合中"
        );
    }

    #[test]
    fn model_info_openai_merges_models_cache_and_unions_with_catalog() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\nmodel_catalog_json = \"catalog.json\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("catalog.json"),
            r#"{"models":[{"slug":"gpt-catalog"}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5-mini"},{"slug":"hcy-kimi/should-ignore"}]}"#,
        )
        .unwrap();
        let info = ModelInfo::load(dir.path()).unwrap();
        assert!(info.available_models.contains("gpt-5"));
        assert!(info.available_models.contains("gpt-catalog"));
        assert!(info.available_models.contains("gpt-5-mini"));
        assert!(!info.available_models.contains("hcy-kimi/should-ignore"));
    }

    #[test]
    fn model_info_cache_follows_referenced_catalog_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            r#"model = "glm-5.3"
model_catalog_json = "models.json"
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("models.json"),
            r#"{"models":[{"slug":"glm-5.3-flash"}]}"#,
        )
        .unwrap();
        let cache = ModelInfoCache::new(dir.path().to_path_buf());
        assert_eq!(
            cache.get().unwrap().available_models,
            HashSet::from(["glm-5.3".to_string(), "glm-5.3-flash".to_string()])
        );

        std::fs::write(
            dir.path().join("models.json"),
            r#"{"models":[{"slug":"deepseek-v4-pro"}]}"#,
        )
        .unwrap();
        assert_eq!(
            cache.get().unwrap().available_models,
            HashSet::from(["glm-5.3".to_string(), "deepseek-v4-pro".to_string()])
        );
    }

    #[test]
    fn model_info_cache_fingerprint_equal_length_writes_and_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let cfg = home.join("config.toml");
        std::fs::write(
            &cfg,
            "model='m'\nmodel_provider='alpha'\nmodel_catalog_json='models.json'\n",
        )
        .unwrap();
        std::fs::write(
            home.join("models.json"),
            r#"{"models":[{"slug":"model-a1"}]}"#,
        )
        .unwrap();
        let cache = ModelInfoCache::new(home.to_path_buf());

        reset_test_model_info_builds();
        assert_eq!(cache.get().unwrap().default_provider, "alpha");
        let initial_builds = test_model_info_builds();
        for _ in 0..20 {
            assert_eq!(cache.get().unwrap().default_provider, "alpha");
        }
        assert_eq!(
            test_model_info_builds(),
            initial_builds,
            "内容指纹未变时必须命中缓存而不重解析 TOML/JSON"
        );

        for i in 0..50 {
            let provider = if i % 2 == 0 { "alpha" } else { "bravo" };
            std::fs::write(
                &cfg,
                format!(
                    "model='m'\nmodel_provider='{provider}'\nmodel_catalog_json='models.json'\n"
                ),
            )
            .unwrap();
            assert_eq!(
                cache.get().unwrap().default_provider,
                provider,
                "等长 config.toml 连写不得返回旧缓存（第 {i} 轮）"
            );
        }

        for i in 0..50 {
            let slug = if i % 2 == 0 { "model-a1" } else { "model-b2" };
            let other = if i % 2 == 0 { "model-b2" } else { "model-a1" };
            std::fs::write(
                home.join("models.json"),
                format!(r#"{{"models":[{{"slug":"{slug}"}}]}}"#),
            )
            .unwrap();
            let info = cache.get().unwrap();
            assert!(
                info.available_models.contains(slug),
                "目录等长连写后必须立即可见 {slug}（第 {i} 轮）"
            );
            assert!(
                !info.available_models.contains(other),
                "目录等长连写后不得残留上一轮的 {other}（第 {i} 轮）"
            );
        }

        std::fs::remove_file(&cfg).unwrap();
        assert!(
            cache.get().is_none(),
            "config.toml 删除后必须 fail closed，不得返回旧缓存"
        );
        std::fs::write(&cfg, "model='m'\nmodel_provider='alpha'\n").unwrap();
        assert_eq!(cache.get().unwrap().default_provider, "alpha");
        std::fs::write(&cfg, "model='m'\nmodel_provider='").unwrap();
        assert!(cache.get().is_none(), "非法 TOML 不得命中旧缓存");
    }

    #[test]
    fn model_info_cache_fingerprint_tracks_openai_models_cache_json() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(
            home.join("config.toml"),
            "model='gpt-base'\nmodel_provider='openai'\n",
        )
        .unwrap();
        let cache = ModelInfoCache::new(home.to_path_buf());
        for i in 0..32 {
            let slug = if i % 2 == 0 { "cache-m1" } else { "cache-m2" };
            let other = if i % 2 == 0 { "cache-m2" } else { "cache-m1" };
            std::fs::write(
                home.join("models_cache.json"),
                format!(r#"{{"models":[{{"slug":"{slug}"}}]}}"#),
            )
            .unwrap();
            let info = cache.get().unwrap();
            assert!(
                info.available_models.contains(slug) && !info.available_models.contains(other),
                "models_cache.json 等长连写必须反映到可用模型（第 {i} 轮）"
            );
        }
    }
    #[test]
    fn p2c_oversize_optional_files_fail_closed_and_never_hit_stale_cache() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(
            home.join("config.toml"),
            "model = \"first\"\nmodel_provider = \"openai\"\nmodel_catalog_json = \"models.json\"\n",
        )
        .unwrap();
        let cache = ModelInfoCache::new(home.to_path_buf());
        let warm = cache.get().expect("catalog 缺失时正常返回缓存");
        assert!(warm.available_models.contains("first"));
        assert!(!warm.available_models.contains("other"));

        // 构造 >32MiB 前导空白的合法 JSON catalog（slug=other）：文件体积超上限但语法完全合法。
        let mut oversize_catalog = vec![b' '; (32 * 1024 * 1024) + 1];
        oversize_catalog.extend_from_slice(br#"{"models":[{"slug":"other"}]}"#);
        std::fs::write(home.join("models.json"), &oversize_catalog).unwrap();
        assert!(
            cache.get().is_none(),
            "catalog 超限必须 fail closed，不得当缺失命中旧缓存返回 first"
        );
        assert!(
            ModelInfo::load(home).is_none(),
            "ModelInfo::load 的 from_settings 不得无界读取超限目录"
        );

        // 恢复小目录（含 other）→ 缓存恢复正常并能解析新值。
        std::fs::write(home.join("models.json"), r#"{"models":[{"slug":"other"}]}"#).unwrap();
        let recovered = cache.get().expect("小目录恢复后缓存恢复工作");
        assert!(recovered.available_models.contains("other"));

        // 同槽缺失与超限的哈希必须区分：缺失时正常，再次超限立即 fail closed。
        std::fs::remove_file(home.join("models.json")).unwrap();
        assert!(cache.get().is_some(), "目录缺失时按既有缺失语义正常返回");
        std::fs::write(home.join("models.json"), &oversize_catalog).unwrap();
        assert!(
            cache.get().is_none(),
            "缺失缓存后写入超限目录不得命中缺失态缓存"
        );
    }

    #[test]
    fn p2c_oversize_models_cache_fail_closed_on_openai() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(
            home.join("config.toml"),
            "model = \"base-m\"\nmodel_provider = \"openai\"\n",
        )
        .unwrap();
        let cache = ModelInfoCache::new(home.to_path_buf());
        assert!(cache.get().is_some());
        let mut oversize_mc = vec![b' '; (32 * 1024 * 1024) + 1];
        oversize_mc.extend_from_slice(br#"{"models":[{"slug":"mc-new"}]}"#);
        std::fs::write(home.join("models_cache.json"), &oversize_mc).unwrap();
        assert!(
            cache.get().is_none(),
            "models_cache.json 超限不得当缺失命中旧缓存"
        );
        assert!(ModelInfo::load(home).is_none());
    }
    #[test]
    fn empty_text_message_is_dropped() {
        let keep = plain_message();
        let (new_body, report) = rewrite_request_body(
            &body(vec![keep.clone(), empty_assistant_message()]),
            "note",
            20,
            true,
            usize::MAX,
            0,
        );
        assert_eq!(report.empty_messages_dropped, 1);
        assert_eq!(new_body["input"], json!([keep]));
    }

    #[test]
    fn empty_text_user_message_is_dropped_too() {
        let keep = plain_message();
        let empty_user = json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": ""}],
        });
        let (new_body, report) = rewrite_request_body(
            &body(vec![empty_user, keep.clone()]),
            "note",
            20,
            true,
            usize::MAX,
            0,
        );
        assert_eq!(report.empty_messages_dropped, 1);
        assert_eq!(new_body["input"], json!([keep]));
    }

    #[test]
    fn message_with_any_nonempty_text_is_kept() {
        let mixed = json!({
            "type": "message",
            "role": "assistant",
            "content": [
                {"type": "output_text", "text": ""},
                {"type": "output_text", "text": "hi"},
            ],
        });
        let (new_body, report) =
            rewrite_request_body(&body(vec![mixed.clone()]), "note", 20, true, usize::MAX, 0);
        assert_eq!(report.empty_messages_dropped, 0);
        assert_eq!(report.empty_parts_stripped, 1);
        assert!(report.changed());
        assert_eq!(
            new_body["input"],
            json!([{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "hi"}],
            }])
        );
    }

    #[test]
    fn message_with_non_text_part_is_kept() {
        let with_image = json!({
            "type": "message",
            "role": "user",
            "content": [
                {"type": "input_text", "text": ""},
                {"type": "input_image", "image_url": "data:x"},
            ],
        });
        let (new_body, report) = rewrite_request_body(
            &body(vec![with_image.clone()]),
            "note",
            20,
            true,
            usize::MAX,
            0,
        );
        assert_eq!(report.empty_messages_dropped, 0);
        assert_eq!(report.empty_parts_stripped, 1);
        assert!(report.changed());
        assert_eq!(
            new_body["input"],
            json!([{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_image", "image_url": "data:x"}],
            }])
        );
    }

    #[test]
    fn custom_tool_call_output_strips_empty_text_part_and_is_idempotent() {
        let tool_call = json!({
            "type": "custom_tool_call",
            "call_id": "call_custom_1",
            "name": "exec",
            "input": "run",
        });
        let tool_output = json!({
            "type": "custom_tool_call_output",
            "call_id": "call_custom_1",
            "output": [
                {"type": "input_text", "text": "Script completed\n"},
                {"type": "input_text", "text": ""},
                {"type": "input_text", "text": "stderr output"},
            ],
        });
        let (new_body, report) = rewrite_request_body(
            &body(vec![tool_call.clone(), tool_output]),
            "note",
            20,
            true,
            usize::MAX,
            0,
        );
        assert_eq!(report.empty_messages_dropped, 0);
        assert_eq!(report.empty_parts_stripped, 1);
        assert_eq!(new_body["input"][0], tool_call);
        assert_eq!(
            new_body["input"][1]["output"],
            json!([
                {"type": "input_text", "text": "Script completed\n"},
                {"type": "input_text", "text": "stderr output"},
            ])
        );
        let (second_body, second_report) =
            rewrite_request_body(&new_body, "note", 20, true, usize::MAX, 0);
        assert_eq!(second_report.empty_parts_stripped, 0);
        assert!(!second_report.changed());
        assert_eq!(second_body, new_body);
    }

    #[test]
    fn function_call_output_strips_empty_text_parts_and_keeps_all_empty_for_pairing() {
        let mixed_output = json!({
            "type": "function_call_output",
            "call_id": "call_mixed",
            "output": [
                {"type": "input_text", "text": ""},
                {"type": "input_text", "text": "ok"},
                {"type": "text", "text": ""},
            ],
        });
        let all_empty_output = json!({
            "type": "function_call_output",
            "call_id": "call_empty",
            "output": [
                {"type": "input_text", "text": ""},
            ],
        });
        let all_empty_custom = json!({
            "type": "custom_tool_call_output",
            "call_id": "call_empty_custom",
            "output": [
                {"type": "input_text", "text": ""},
            ],
        });
        let (new_body, report) = rewrite_request_body(
            &body(vec![
                mixed_output,
                all_empty_output.clone(),
                all_empty_custom.clone(),
            ]),
            "note",
            20,
            true,
            usize::MAX,
            0,
        );
        assert_eq!(report.empty_messages_dropped, 0);
        assert_eq!(report.empty_parts_stripped, 2);
        assert_eq!(
            new_body["input"][0]["output"],
            json!([{"type": "input_text", "text": "ok"}])
        );
        assert_eq!(new_body["input"][1], all_empty_output);
        assert_eq!(new_body["input"][2], all_empty_custom);
    }

    #[test]
    fn agent_message_and_orphan_strip_mixed_empty_text_parts() {
        let am = json!({
            "type": "agent_message",
            "id": "amsg_1",
            "content": [
                {"type": "input_text", "text": ""},
                {"type": "input_text", "text": "done"},
            ],
        });
        let mut orph = orphan();
        orph["output"] = json!([
            {"type": "input_text", "text": ""},
            {"type": "input_text", "text": "payload"},
        ]);
        let (new_body, report) =
            rewrite_request_body(&body(vec![am, orph]), "note", 20, false, usize::MAX, 0);
        assert_eq!(report.agent_messages_normalized, 1);
        assert_eq!(report.orphan_outputs, 1);
        assert_eq!(report.empty_parts_stripped, 2);
        assert_eq!(
            new_body["input"][0]["content"],
            json!([{"type": "output_text", "text": "done"}])
        );
        assert_eq!(
            new_body["input"][1]["content"],
            json!([{"type": "input_text", "text": "payload"}])
        );
    }

    #[test]
    fn normal_items_untouched_and_order_kept() {
        let items = vec![plain_message(), paired_call(), paired_output(), orphan()];
        let (new_body, report) =
            rewrite_request_body(&body(items.clone()), "note", 20, true, usize::MAX, 0);
        assert_eq!(report.orphan_outputs, 1);
        assert_eq!(new_body["input"][0], items[0]);
        assert_eq!(new_body["input"][1], items[1]);
        assert_eq!(new_body["input"][2], items[2]);
        assert_eq!(new_body["input"][3]["role"], "user");
        // 原始 body 未被就地修改
        assert_eq!(items[3], orphan());
    }

    #[test]
    fn legacy_search_detection_only_for_old_shape() {
        assert!(is_legacy_web_search(&legacy_search()));
        let mut item = legacy_search();
        item["action"] = json!({"type": "search", "queries": ["x"]});
        assert!(!is_legacy_web_search(&item));
        let mut item = legacy_search();
        item["action"] = json!({"type": "search", "query": "x", "queries": ["x"]});
        assert!(!is_legacy_web_search(&item));
        let mut item = legacy_search();
        item["action"] = json!({"type": "open_page", "query": "x"});
        assert!(!is_legacy_web_search(&item));
        assert!(!is_legacy_web_search(&plain_message()));
    }

    #[test]
    fn web_search_note_mode_default() {
        let (new_body, report) = rewrite_request_body(
            &body(vec![plain_message(), legacy_search()]),
            "note",
            20,
            true,
            usize::MAX,
            0,
        );
        assert_eq!(report.web_search_noted, 1);
        let note = &new_body["input"][1];
        assert_eq!(note["type"], "message");
        assert_eq!(note["role"], "user");
        assert_eq!(
            note["content"][0]["text"],
            "[历史记录] 本会话早期执行过一次联网搜索：sprite-anim 现状"
        );
    }

    #[test]
    fn web_search_drop_mode() {
        let (new_body, report) = rewrite_request_body(
            &body(vec![plain_message(), legacy_search()]),
            "drop",
            20,
            true,
            usize::MAX,
            0,
        );
        assert_eq!(report.web_search_dropped, 1);
        assert_eq!(new_body["input"], json!([plain_message()]));
    }

    #[test]
    fn web_search_normalize_mode_inserts_reasoning() {
        let (new_body, report) = rewrite_request_body(
            &body(vec![plain_message(), legacy_search()]),
            "normalize",
            20,
            true,
            usize::MAX,
            0,
        );
        assert_eq!(report.web_search_normalized, 1);
        let reasoning = &new_body["input"][1];
        let call = &new_body["input"][2];
        assert_eq!(reasoning["type"], "reasoning");
        assert_eq!(reasoning["content"][0]["type"], "reasoning_text");
        assert_eq!(
            call["action"],
            json!({"type": "search", "queries": ["sprite-anim 现状"]})
        );
    }

    #[test]
    fn note_max_falls_back_to_drop() {
        let mut items = vec![plain_message()];
        for i in 0..3 {
            let mut s = legacy_search();
            s["id"] = json!(format!("ws_{i}"));
            items.push(s);
        }
        let (new_body, report) = rewrite_request_body(&body(items), "note", 2, true, usize::MAX, 0);
        assert_eq!(report.web_search_dropped, 3);
        assert_eq!(report.web_search_noted, 0);
        assert!(!report.notes.is_empty());
        assert_eq!(new_body["input"], json!([plain_message()]));
    }

    #[test]
    fn rewrite_is_idempotent() {
        let b = body(vec![
            plain_message(),
            orphan(),
            paired_call(),
            paired_output(),
            legacy_search(),
        ]);
        let (once, _) = rewrite_request_body(&b, "note", 20, true, usize::MAX, 0);
        let (twice, report2) = rewrite_request_body(&once, "note", 20, true, usize::MAX, 0);
        assert_eq!(twice, once);
        assert!(!report2.changed());
    }

    #[test]
    fn input_not_a_list_is_untouched() {
        let b = json!({"model": "m", "input": "hello"});
        let (new_body, report) = rewrite_request_body(&b, "note", 20, true, usize::MAX, 0);
        assert_eq!(new_body, b);
        assert!(!report.changed());
    }
    fn img_output(call_id: &str, mb: f64) -> Value {
        let base64_len = (mb * 1024.0 * 1024.0) as usize;
        json!({
            "type": "function_call_output",
            "call_id": call_id,
            "output": [{"type": "input_image", "image_url": format!("data:image/png;base64,{}", "x".repeat(base64_len))}],
        })
    }

    #[test]
    fn image_output_detection() {
        assert!(is_image_output(&img_output("c1", 1.0)));
        assert!(!is_image_output(&paired_output()));
        assert!(!is_image_output(&orphan()));
        assert!(!is_image_output(&plain_message()));
        assert!(!is_image_output(
            &json!({"type":"function_call_output","call_id":"c1","output":"text"})
        ));
    }

    #[test]
    fn slim_replaces_image_with_placeholder() {
        let item = img_output("view_image_287_abc", 3.0);
        let slimmed = slim_image_output(&item);
        let output = slimmed["output"].as_array().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["type"], "input_text");
        let text = output[0]["text"].as_str().unwrap();
        assert!(text.contains("图片输出已省略"), "占位文本应说明已省略");
        assert!(
            text.contains("view_image_287_abc"),
            "占位文本应包含 call_id"
        );
    }

    #[test]
    fn slim_preserves_recent_images() {
        let items: Vec<Value> = (0..10)
            .map(|i| img_output(&format!("img_{i}"), 1.0))
            .collect();
        let mut report = RewriteReport::default();
        // 阈值设为 5 MB：10 张 x 1 MB = 10 MB > 5 MB，需要替换到 <= 5 MB
        let result = slim_oversized_images(items, &mut report, 3, 5 * 1024 * 1024, None);
        assert!(report.images_slimmed > 0, "超阈值应触发瘦身");
        assert!(report.images_slimmed <= 7, "最多替换到只剩 3 张");
        // 最后 3 张不动
        for item in &result[7..10] {
            assert_eq!(
                item["output"][0]["type"], "input_image",
                "最近 3 张不应被替换"
            );
        }
        // 已替换的旧图在最前面，且回落阈值以下即停。
        let slimmed = report.images_slimmed as usize;
        for item in &result[..slimmed] {
            assert_eq!(item["output"][0]["type"], "input_text");
        }
        assert_eq!(
            result[slimmed]["output"][0]["type"], "input_image",
            "一旦低于阈值应立即停止替换后续图片"
        );
    }

    #[test]
    fn slim_short_circuits_when_raw_body_bytes_under_threshold() {
        let items: Vec<Value> = (0..6)
            .map(|i| img_output(&format!("img_{i}"), 1.0))
            .collect();
        let mut report = RewriteReport::default();
        // 即使真实 items 体积为 6 MB > 2 MB 阈值，入站原始字节数 <= 阈值时必须 O(1) 短路不改写。
        let result = slim_oversized_images(
            items.clone(),
            &mut report,
            2,
            2 * 1024 * 1024,
            Some(1024 * 1024),
        );
        assert_eq!(report.images_slimmed, 0);
        assert_eq!(result, items);
    }

    #[test]
    fn slim_noop_when_under_threshold() {
        let items: Vec<Value> = (0..3)
            .map(|i| img_output(&format!("img_{i}"), 0.5))
            .collect();
        let mut report = RewriteReport::default();
        let result = slim_oversized_images(items.clone(), &mut report, 2, 80 * 1024 * 1024, None);
        assert_eq!(report.images_slimmed, 0, "不超阈值不应瘦身");
        assert_eq!(result.len(), items.len());
    }

    #[test]
    fn slim_noop_when_few_images() {
        let items: Vec<Value> = (0..3)
            .map(|i| img_output(&format!("img_{i}"), 1.0))
            .collect();
        let mut report = RewriteReport::default();
        let _ = slim_oversized_images(items, &mut report, 5, 1, None);
        assert_eq!(report.images_slimmed, 0, "图片数不超过保留数时不瘦身");
    }

    #[test]
    fn slim_ignores_non_image_outputs() {
        let mut items: Vec<Value> = (0..8)
            .map(|i| img_output(&format!("img_{i}"), 1.0))
            .collect();
        items.push(paired_output());
        items.push(orphan());
        let mut report = RewriteReport::default();
        let result = slim_oversized_images(items, &mut report, 3, 4 * 1024 * 1024, None);
        assert!(report.images_slimmed > 0);
        // 非图片条目不受影响
        let last_two = &result[result.len() - 2..];
        assert_eq!(last_two[0]["type"], "function_call_output");
        assert_eq!(last_two[1]["type"], "function_call_output");
    }

    #[test]
    fn full_pipeline_slims_oversized_images() {
        let mut items: Vec<Value> = vec![orphan()];
        for i in 0..8 {
            items.push(img_output(&format!("img_{i}"), 1.0));
        }
        let b = body(items);
        let (new_body, report) = rewrite_request_body(&b, "note", 20, true, 3 * 1024 * 1024, 3);
        assert!(report.orphan_outputs > 0, "孤儿规则仍应生效");
        assert!(report.images_slimmed > 0, "超阈值应触发图片瘦身");
        let out_items = new_body["input"].as_array().unwrap();
        // 最后 3 张图片不应被替换
        let img_count = out_items.iter().filter(|i| is_image_output(i)).count();
        assert!(img_count >= 3, "至少保留最近 3 张图片");
    }

    #[test]
    fn multi_image_tool_modes_behave_as_configured() {
        let items = vec![
            img_output("img_1", 0.01),
            img_output("img_2", 0.01),
            img_output("img_3", 0.01),
        ];
        let b = body(items);

        // TextifyAll: 全部纯文本化
        let (all_out, all_rep) = rewrite_request_body_with_options(
            &b,
            &RewriteOptions {
                multi_image_tool_mode: crate::config::ImageMultiToolMode::TextifyAll,
                image_slim_threshold_bytes: usize::MAX,
                ..Default::default()
            },
        );
        assert_eq!(all_rep.image_tool_results_text_only, 3);
        assert_eq!(
            all_out["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|i| is_image_output(i))
                .count(),
            0
        );

        // KeepLatest: 仅保留最新 1 张，其余纯文本化
        let (latest_out, latest_rep) = rewrite_request_body_with_options(
            &b,
            &RewriteOptions {
                multi_image_tool_mode: crate::config::ImageMultiToolMode::KeepLatest,
                image_slim_threshold_bytes: usize::MAX,
                ..Default::default()
            },
        );
        assert_eq!(latest_rep.image_tool_results_text_only, 2);
        let latest_items = latest_out["input"].as_array().unwrap();
        assert!(!is_image_output(&latest_items[0]));
        assert!(!is_image_output(&latest_items[1]));
        assert!(is_image_output(&latest_items[2]));

        // Passthrough: 原样保留
        let (_pass_out, pass_rep) = rewrite_request_body_with_options(
            &b,
            &RewriteOptions {
                multi_image_tool_mode: crate::config::ImageMultiToolMode::Passthrough,
                image_slim_threshold_bytes: usize::MAX,
                ..Default::default()
            },
        );
        assert_eq!(pass_rep.image_tool_results_text_only, 0);
        assert!(!pass_rep.changed());
    }

    #[test]
    fn strip_encrypted_reasoning_flag_controls_opaque_ciphertext() {
        let rs = json!({
            "type": "reasoning",
            "id": "rs_opaque",
            "summary": [{"type": "summary_text", "text": "visible summary"}],
            "encrypted_content": "gAAAAABmQ0PlexampleOpaqueEncryptedBlobNotAUuidReference",
        });
        let b = body(vec![rs]);

        let (_kept, kept_rep) = rewrite_request_body_with_options(
            &b,
            &RewriteOptions {
                strip_encrypted_reasoning: false,
                ..Default::default()
            },
        );
        assert_eq!(kept_rep.unverifiable_encrypted_content_stripped, 0);

        let (stripped, strip_rep) = rewrite_request_body_with_options(
            &b,
            &RewriteOptions {
                strip_encrypted_reasoning: true,
                ..Default::default()
            },
        );
        assert_eq!(strip_rep.unverifiable_encrypted_content_stripped, 1);
        assert!(stripped["input"][0].get("encrypted_content").is_none());
        assert_eq!(
            stripped["input"][0]["summary"][0]["text"],
            "visible summary"
        );
    }

    #[test]
    fn effective_compat_threshold_override_takes_effect() {
        let mut items: Vec<Value> = Vec::new();
        for i in 0..4 {
            items.push(img_output(&format!("img_{i}"), 1.0));
        }
        let b = body(items);
        let compat = crate::config::EffectiveCompat {
            image_slim_threshold_mb: 2,
            image_slim_keep_recent: 1,
            ..Default::default()
        };
        let (_out, rep) = rewrite_request_body_with_options(&b, &RewriteOptions::from(&compat));
        assert!(rep.images_slimmed >= 1);

        let disabled = crate::config::EffectiveCompat {
            image_slim_threshold_mb: 0,
            image_slim_keep_recent: 1,
            ..Default::default()
        };
        let (_out2, rep2) = rewrite_request_body_with_options(&b, &RewriteOptions::from(&disabled));
        assert_eq!(rep2.images_slimmed, 0);
    }

    fn rewrite_public(items: Vec<Value>) -> (Value, RewriteReport) {
        rewrite_request_body_with_options(&body(items), &RewriteOptions::default())
    }

    fn user_message_text(item: &Value) -> &str {
        assert_eq!(item["type"], "message", "应转换为普通 message：{item}");
        assert_eq!(item["role"], "user", "应转换为 user 消息：{item}");
        let content = item["content"].as_array().expect("content 数组");
        assert_eq!(content.len(), 1, "单条文本分片：{item}");
        assert_eq!(content[0]["type"], "input_text");
        content[0]["text"].as_str().expect("文本内容")
    }

    fn assert_no_empty_name_function_call(items: &[Value]) {
        for item in items {
            if item["type"] == "function_call" {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                assert!(
                    !name.trim().is_empty(),
                    "不得残留空 name function_call：{item}"
                );
            }
        }
    }

    #[test]
    fn empty_function_name_minimal_parallel_tail_converts_pair_and_preserves_text() {
        let c1 = json!({"type": "function_call", "id": "fc_1", "status": "completed", "name": "exec_command", "call_id": "call_1", "arguments": "{\"cmd\":\"dir\"}"});
        let c2 = json!({"type": "function_call", "id": "fc_2", "status": "completed", "name": "read_file", "call_id": "call_2", "arguments": "{\"path\":\"a.txt\"}"});
        let args3 = "{\"cmd\": \"echo 你好  world\", \"timeout\": 30, \"nested\": {\"k\": [1, 2]}}";
        let c3 = json!({"type": "function_call", "id": "fc_3", "status": "completed", "name": "", "call_id": "", "arguments": args3});
        let out1 = json!({"type": "function_call_output", "call_id": "call_1", "output": "dir output\nline2"});
        let out2 =
            json!({"type": "function_call_output", "call_id": "call_2", "output": "file body"});
        let out3 =
            json!({"type": "function_call_output", "call_id": "", "output": "unsupported call: "});

        let (out_body, report) = rewrite_public(vec![
            c1.clone(),
            c2.clone(),
            c3,
            out1.clone(),
            out2.clone(),
            out3,
        ]);
        assert!(report.changed(), "空工具名必须触发出口改写");
        assert_eq!(
            report.tool_rounds_repaired, 0,
            "正常并行工具回合不得被误修补"
        );
        assert_eq!(report.empty_function_names_normalized, 2);

        let items = out_body["input"].as_array().unwrap();
        assert_eq!(items.len(), 6, "两个无效条目各转为一条说明消息，总数不变");
        assert_eq!(
            &items[..4],
            &[c1, c2, out1, out2],
            "正常并行 calls 与 outputs 必须逐字节不变且保持相邻"
        );
        let call_text = user_message_text(&items[4]);
        assert!(call_text.contains("历史工具调用未执行（工具名为空）"));
        assert!(
            call_text.ends_with(args3),
            "arguments 原文（含空格与格式）逐字保留"
        );
        let out_text = user_message_text(&items[5]);
        assert!(out_text.contains("历史工具调用未执行（工具名为空）"));
        assert!(
            out_text.ends_with("unsupported call: "),
            "output 尾空格逐字保留"
        );

        assert_no_empty_name_function_call(items);
        for item in items {
            assert_ne!(item["output"], "aborted", "不得伪造失败输出：{item}");
            if item["type"] == "function_call_output" {
                assert_ne!(
                    item["call_id"], "",
                    "不得残留空 call_id 的异常 output：{item}"
                );
            }
        }

        let (second_body, second_report) =
            rewrite_request_body_with_options(&out_body, &RewriteOptions::default());
        assert_eq!(second_body, out_body, "连续两次 rewrite 第二次必须零变化");
        assert!(!second_report.changed());
        assert_eq!(second_report.empty_function_names_normalized, 0);
    }

    #[test]
    fn empty_function_name_with_valid_call_id_and_missing_output() {
        for name_value in [
            Some(json!("")),
            Some(json!("   \t\n")),
            Some(Value::Null),
            None,
        ] {
            let mut call = json!({"type": "function_call", "id": "fc_bad", "call_id": "call_bad_1", "arguments": "{\"path\":\"/tmp/带 空格.txt\"}"});
            if let Some(nv) = name_value {
                call["name"] = nv;
            }
            let output = json!({"type": "function_call_output", "call_id": "call_bad_1", "output": "unsupported call: call_bad_1  "});
            let (out_body, report) = rewrite_public(vec![call, output]);
            assert!(report.changed());
            assert_eq!(report.tool_rounds_repaired, 0);
            assert_eq!(report.empty_function_names_normalized, 2);
            let items = out_body["input"].as_array().unwrap();
            assert_eq!(items.len(), 2);
            let t0 = user_message_text(&items[0]);
            assert!(t0.contains("历史工具调用未执行（工具名为空）"));
            assert!(t0.ends_with("{\"path\":\"/tmp/带 空格.txt\"}"));
            let t1 = user_message_text(&items[1]);
            assert!(t1.contains("历史工具调用未执行（工具名为空）"));
            assert!(
                t1.ends_with("unsupported call: call_bad_1  "),
                "output 尾部空格逐字保留"
            );
            assert!(items.iter().all(|i| i["type"] != "function_call_output"));

            let (second_body, second_report) =
                rewrite_request_body_with_options(&out_body, &RewriteOptions::default());
            assert_eq!(second_body, out_body);
            assert!(!second_report.changed());
        }

        // 仅空 name call、无对应 output：只转说明，不合成任何 output。
        let lonely = json!({"type": "function_call", "name": "", "call_id": "call_lonely", "arguments": "{\"only\":true}"});
        let (out_body, report) = rewrite_public(vec![lonely]);
        assert!(report.changed());
        assert_eq!(
            report.tool_rounds_repaired, 0,
            "不得为空 name call 补 aborted"
        );
        assert_eq!(report.empty_function_names_normalized, 1);
        let items = out_body["input"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert!(user_message_text(&items[0]).ends_with("{\"only\":true}"));
    }

    #[test]
    fn empty_function_name_valid_name_empty_call_id_untouched() {
        let items = vec![
            json!({"type": "function_call", "id": "fc_a", "name": "exec_command", "call_id": "", "arguments": "{\"cmd\":\"dir\"}"}),
            json!({"type": "function_call", "id": "fc_b", "name": "read_file", "call_id": "", "arguments": "{\"path\":\"b\"}"}),
            json!({"type": "function_call_output", "call_id": "", "output": "ok-a"}),
            json!({"type": "function_call_output", "call_id": "", "output": "ok-b"}),
        ];
        let original = body(items);
        let (out_body, report) =
            rewrite_request_body_with_options(&original, &RewriteOptions::default());
        assert!(
            !report.changed(),
            "name 正常仅 call_id 为空属于上游 200 合法形状，不得改动"
        );
        assert_eq!(report.empty_function_names_normalized, 0);
        assert_eq!(out_body, original, "整份请求体逐字段保持原样");
    }

    #[test]
    fn empty_function_name_normal_tool_rounds_untouched_and_existing_repair_kept() {
        let items = vec![
            paired_call(),
            json!({"type": "function_call", "call_id": "call_2", "name": "read_file", "arguments": "{\"p\":1}"}),
            paired_output(),
            json!({"type": "function_call_output", "call_id": "call_2", "output": "ok2"}),
            plain_message(),
        ];
        let original = body(items);
        let (out_body, report) =
            rewrite_request_body_with_options(&original, &RewriteOptions::default());
        assert!(!report.changed());
        assert_eq!(out_body, original);

        // 与既有工具回合修复并存：正常缺 output 的 call 仍按原规则补 aborted，空 name call 不补。
        let normal_missing = json!({"type": "function_call", "call_id": "call_missing", "name": "exec_command", "arguments": "{}"});
        let bad_name =
            json!({"type": "function_call", "name": "", "call_id": "", "arguments": "{\"x\":1}"});
        let (mixed_body, mixed_report) = rewrite_public(vec![normal_missing, bad_name]);
        assert_eq!(
            mixed_report.tool_rounds_repaired, 1,
            "正常缺结果 call 的原修补逻辑不回归"
        );
        let mixed_items = mixed_body["input"].as_array().unwrap();
        assert_eq!(mixed_items[0]["type"], "function_call");
        assert_eq!(mixed_items[1]["type"], "function_call_output");
        assert_eq!(mixed_items[1]["call_id"], "call_missing");
        assert_eq!(mixed_items[1]["output"], "aborted");
        assert_eq!(
            mixed_items.len(),
            3,
            "空 name call 转为一条消息，不额外补 output"
        );
        assert!(user_message_text(&mixed_items[2]).ends_with("{\"x\":1}"));
    }

    #[test]
    fn empty_function_name_mixed_parallel_conservative_pairing() {
        // A. 正常空 call_id 与空 name 空 call_id 混合：按序归属，绝不错配正常 output。
        let a_norm = json!({"type": "function_call", "name": "exec_command", "call_id": "", "arguments": "{\"cmd\":\"a\"}"});
        let b_bad = json!({"type": "function_call", "name": "", "call_id": "", "arguments": "{\"cmd\":\"b\"}"});
        let out_a = json!({"type": "function_call_output", "call_id": "", "output": "result-a"});
        let out_b =
            json!({"type": "function_call_output", "call_id": "", "output": "unsupported call: "});
        let (out_body, report) = rewrite_public(vec![a_norm.clone(), b_bad, out_a.clone(), out_b]);
        assert!(report.changed());
        assert_eq!(report.tool_rounds_repaired, 0);
        assert_eq!(report.empty_function_names_normalized, 2);
        let items = out_body["input"].as_array().unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0], a_norm, "正常空 call_id 调用保持原样");
        assert_eq!(
            items[1], out_a,
            "正常空 call_id 输出不错配、不丢失且与调用相邻"
        );
        assert!(user_message_text(&items[2]).ends_with("{\"cmd\":\"b\"}"));
        assert!(user_message_text(&items[3]).ends_with("unsupported call: "));
        assert_no_empty_name_function_call(items);

        let (second_body, second_report) =
            rewrite_request_body_with_options(&out_body, &RewriteOptions::default());
        assert_eq!(second_body, out_body);
        assert!(!second_report.changed());

        // B. 前置无空 call_id 调用的孤儿空 call_id output：保守不抢配给后续空 name call。
        let stray_out =
            json!({"type": "function_call_output", "call_id": "", "output": "stray output"});
        let later_bad = json!({"type": "function_call", "name": " ", "call_id": "", "arguments": "{\"later\":1}"});
        let (out_b_body, _) = rewrite_public(vec![stray_out.clone(), later_bad]);
        let b_items = out_b_body["input"].as_array().unwrap();
        assert!(
            b_items.contains(&stray_out),
            "无明确归属的 output 不擅自改写或错配"
        );
        assert_no_empty_name_function_call(b_items);
        let converted_notes: Vec<&str> = b_items
            .iter()
            .filter(|i| i["type"] == "message")
            .map(user_message_text)
            .collect();
        assert_eq!(
            converted_notes.len(),
            1,
            "只生成空 name call 自身的说明，不伪造配对输出说明"
        );
        assert!(converted_notes[0].ends_with("{\"later\":1}"));
        assert!(!converted_notes[0].contains("stray output"));

        // C. 多个非空 call_id 的空 name 混在正常并行调用中：正常项连续不变，异常项全部转说明。
        let bad1 = json!({"type": "function_call", "name": "", "call_id": "bad_1", "arguments": "{\"n\":1}"});
        let good1 = json!({"type": "function_call", "name": "exec_command", "call_id": "g_1", "arguments": "{\"n\":0}"});
        let bad2 = json!({"type": "function_call", "name": " ", "call_id": "bad_2", "arguments": "{\"n\":2}"});
        let out_bad1 = json!({"type": "function_call_output", "call_id": "bad_1", "output": "unsupported call: bad_1"});
        let out_g1 =
            json!({"type": "function_call_output", "call_id": "g_1", "output": "good result"});
        let out_bad2 = json!({"type": "function_call_output", "call_id": "bad_2", "output": "unsupported call: bad_2"});
        let (c_body, c_report) = rewrite_public(vec![
            bad1,
            good1.clone(),
            bad2,
            out_bad1,
            out_g1.clone(),
            out_bad2,
        ]);
        assert!(c_report.changed());
        assert_eq!(c_report.tool_rounds_repaired, 0);
        assert_eq!(c_report.empty_function_names_normalized, 4);
        let c_items = c_body["input"].as_array().unwrap();
        assert_eq!(c_items.len(), 6);
        assert_eq!(c_items[0], good1);
        assert_eq!(c_items[1], out_g1);
        assert_no_empty_name_function_call(c_items);
        let notes: Vec<&str> = c_items[2..].iter().map(user_message_text).collect();
        assert_eq!(notes.len(), 4);
        for expected_tail in [
            "{\"n\":1}",
            "{\"n\":2}",
            "unsupported call: bad_1",
            "unsupported call: bad_2",
        ] {
            assert!(
                notes.iter().any(|t| t.ends_with(expected_tail)),
                "缺少原文结尾 {expected_tail}：{notes:?}"
            );
        }
    }
}
