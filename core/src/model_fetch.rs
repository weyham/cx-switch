//! 上游可用模型列表拉取（复用 `ureq 3`，零新增依赖）。
//!
//! 兼容两类响应形态：
//! - OpenAI 兼容：`{ data: [{ id, owned_by?, supported_endpoint_types? }] }`
//! - Codex / GLM 目录：`{ models: [{ slug?, id? }] }`
//!
//! 安全边界：
//! - API Key 仅在内存用于当次 GET 请求，绝不落盘、不进日志、不回显；
//! - 遇 401/403 立即中止（不再拿错 Key 反复探测候选端点）；
//! - 15 秒超时、4 MiB 响应体上限、限制重定向次数；错误信息统一经过脱敏。

use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::server::redact_secret_like_tokens;

const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const ERROR_BODY_SNIPPET_LIMIT: usize = 256;
const NON_CHAT_ENDPOINT_TYPES: [&str; 4] = [
    "image-generation",
    "openai-video",
    "embeddings",
    "jina-rerank",
];

/// 拉取到的单个上游模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchedModel {
    pub id: String,
    pub owned_by: Option<String>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub supported_reasoning_levels: Option<Vec<String>>,
    #[serde(default)]
    pub default_reasoning_level: Option<String>,
    #[serde(default)]
    pub input_modalities: Option<Vec<String>>,
}

/// 拉取结果（含实际命中的候选 URL，不含任何凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchModelsResult {
    pub url_used: String,
    pub models: Vec<FetchedModel>,
    /// models.dev 元数据目录是否可用（缓存命中、拉取成功或 stale 回退成功）。
    #[serde(default, rename = "metadataAvailable")]
    pub metadata_available: bool,
    /// 本次是否实际用 models.dev 为某个模型的空字段补到了值。
    #[serde(default, rename = "metadataEnriched")]
    pub metadata_enriched: bool,
}

#[derive(Debug, Deserialize)]
struct ModelsResponse {
    data: Option<Vec<ModelEntry>>,
    models: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ModelEntry {
    id: String,
    owned_by: Option<String>,
    #[serde(default)]
    supported_endpoint_types: Option<Value>,
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

#[derive(Default, Clone)]
struct ModelMetadata {
    context_window: Option<u64>,
    supported_reasoning_levels: Option<Vec<String>>,
    default_reasoning_level: Option<String>,
    input_modalities: Option<Vec<String>>,
}

impl ModelMetadata {
    fn merge_missing(&mut self, other: &ModelMetadata) {
        if self.context_window.is_none() {
            self.context_window = other.context_window;
        }
        if self.supported_reasoning_levels.is_none() {
            self.supported_reasoning_levels = other.supported_reasoning_levels.clone();
        }
        if self.default_reasoning_level.is_none() {
            self.default_reasoning_level = other.default_reasoning_level.clone();
        }
        if self.input_modalities.is_none() {
            self.input_modalities = other.input_modalities.clone();
        }
    }
}

fn non_empty_str(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    let arr = value.as_array()?;
    let mut out = Vec::new();
    for item in arr {
        let s = non_empty_str(item).or_else(|| {
            item.get("effort")
                .and_then(non_empty_str)
                .or_else(|| item.get("id").and_then(non_empty_str))
        });
        if let Some(s) = s {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn normalize_input_modalities(values: Option<Vec<String>>) -> Option<Vec<String>> {
    let values = values?;
    let mut out = Vec::new();
    for value in values {
        let value = value.trim().to_ascii_lowercase();
        let normalized = if value == "text" {
            "text"
        } else if value.starts_with("image") {
            "image"
        } else if value.starts_with("audio") {
            "audio"
        } else {
            continue;
        };
        if !out.iter().any(|existing| existing == normalized) {
            out.push(normalized.to_string());
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn first_meta_value<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|k| obj.get(*k).filter(|v| !v.is_null()))
}

fn extract_metadata(obj: &Value) -> ModelMetadata {
    let context_window = first_meta_value(
        obj,
        &[
            "context_window",
            "contextWindow",
            "context_window_size",
            "contextWindowSize",
        ],
    )
    .and_then(Value::as_u64)
    .filter(|n| *n > 0);
    let supported_reasoning_levels = first_meta_value(
        obj,
        &[
            "supported_reasoning_levels",
            "supportedReasoningLevels",
            "reasoning_levels",
        ],
    )
    .and_then(string_list);
    let default_reasoning_level = first_meta_value(
        obj,
        &[
            "default_reasoning_level",
            "defaultReasoningLevel",
            "default_reasoning_effort",
        ],
    )
    .and_then(non_empty_str);
    let input_modalities = first_meta_value(obj, &["input_modalities", "inputModalities"])
        .and_then(string_list)
        .and_then(|values| normalize_input_modalities(Some(values)));
    ModelMetadata {
        context_window,
        supported_reasoning_levels,
        default_reasoning_level,
        input_modalities,
    }
}

fn metadata_from_models_dev_entry(obj: &Value) -> ModelMetadata {
    let context_window = obj
        .pointer("/limit/context")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0);
    let input_modalities = obj
        .pointer("/modalities/input")
        .and_then(string_list)
        .and_then(|values| normalize_input_modalities(Some(values)));
    let mut supported_reasoning_levels = first_meta_value(
        obj,
        &["supported_reasoning_levels", "supportedReasoningLevels"],
    )
    .and_then(string_list);
    if supported_reasoning_levels.is_none() {
        if let Some(options) = obj.get("reasoning_options").and_then(Value::as_array) {
            for opt in options {
                if opt.get("type").and_then(Value::as_str) == Some("effort") {
                    if let Some(values) = opt.get("values").and_then(string_list) {
                        supported_reasoning_levels = Some(values);
                        break;
                    }
                }
            }
        }
    }
    let supported_reasoning_levels = supported_reasoning_levels
        .map(|levels| crate::reasoning::canonical_reasoning_levels(&levels))
        .filter(|levels| !levels.is_empty());
    let default_reasoning_level = first_meta_value(
        obj,
        &["default_reasoning_level", "default_reasoning_effort"],
    )
    .and_then(non_empty_str)
    .or_else(|| {
        supported_reasoning_levels
            .as_ref()
            .and_then(|levels| crate::reasoning::default_reasoning_level(levels, None))
    });
    ModelMetadata {
        context_window,
        supported_reasoning_levels,
        default_reasoning_level,
        input_modalities,
    }
}

fn is_non_chat_model(entry: &ModelEntry) -> bool {
    let Some(Value::Array(types)) = &entry.supported_endpoint_types else {
        return false;
    };
    types
        .first()
        .and_then(Value::as_str)
        .is_some_and(|t| NON_CHAT_ENDPOINT_TYPES.contains(&t))
}

fn push_unique(out: &mut Vec<String>, candidate: String) {
    if !out.contains(&candidate) {
        out.push(candidate);
    }
}

/// 由上游 `upstream` 构造按优先级排序的候选 `/models` 端点。
pub fn candidate_urls(upstream: &str) -> Result<Vec<String>, String> {
    let trimmed = upstream.trim().trim_end_matches('/');
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err("上游地址必须以 http:// 或 https:// 开头".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("上游地址无效：{e}"))?;
    let mut urls = Vec::new();
    let path = parsed.path().trim_end_matches('/');

    if path.ends_with("/v1") {
        push_unique(&mut urls, format!("{trimmed}/models"));
    } else {
        push_unique(&mut urls, format!("{trimmed}/v1/models"));
        push_unique(&mut urls, format!("{trimmed}/models"));
    }

    // 兼容 `/coding/v1`、`/api/v1` 等子路径：首试 404/405 时回退到 `{origin}/v1/models`。
    if !path.is_empty() && path != "/v1" {
        let origin = parsed.origin().ascii_serialization();
        if !origin.is_empty() && origin != "null" {
            push_unique(&mut urls, format!("{origin}/v1/models"));
        }
    }
    Ok(urls)
}

/// 解析响应体为去重排序的 [`FetchedModel`] 列表。
pub fn parse_models_response(body: &[u8]) -> Result<Vec<FetchedModel>, String> {
    let resp: ModelsResponse =
        serde_json::from_slice(body).map_err(|e| format!("模型列表 JSON 解析失败：{e}"))?;
    let mut map: BTreeMap<String, (Option<String>, ModelMetadata)> = BTreeMap::new();

    if let Some(data) = resp.data {
        for entry in data {
            if is_non_chat_model(&entry) {
                continue;
            }
            let id = entry.id.trim().to_string();
            if id.is_empty() {
                continue;
            }
            let owned_by = entry
                .owned_by
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let meta = extract_metadata(&Value::Object(entry.extra));
            map.entry(id)
                .and_modify(|(owner, m)| {
                    if owner.is_none() {
                        *owner = owned_by.clone();
                    }
                    m.merge_missing(&meta);
                })
                .or_insert((owned_by, meta));
        }
    } else if let Some(Value::Array(entries)) = resp.models {
        for item in entries {
            let id = ["slug", "id"]
                .iter()
                .find_map(|k| item.get(*k).and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(id) = id {
                let owned_by = item
                    .get("owned_by")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let meta = extract_metadata(&item);
                map.entry(id.to_string())
                    .and_modify(|(owner, m)| {
                        if owner.is_none() {
                            *owner = owned_by.clone();
                        }
                        m.merge_missing(&meta);
                    })
                    .or_insert((owned_by, meta));
            }
        }
    } else {
        return Err("响应中未找到 data 或 models 列表".to_string());
    }

    Ok(map
        .into_iter()
        .map(|(id, (owned_by, m))| FetchedModel {
            id,
            owned_by,
            context_window: m.context_window,
            supported_reasoning_levels: m.supported_reasoning_levels,
            default_reasoning_level: m.default_reasoning_level,
            input_modalities: m.input_modalities,
        })
        .collect())
}

fn read_limited_body(
    resp: &mut ureq::http::Response<ureq::Body>,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let reader = resp.body_mut().as_reader().take((limit + 1) as u64);
    let mut reader = reader;
    reader
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取模型列表响应失败：{e}"))?;
    if buf.len() > limit {
        return Err(format!(
            "模型列表响应超过 {} MiB 安全上限",
            limit / 1024 / 1024
        ));
    }
    Ok(buf)
}

fn snippet_of(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let redacted = redact_secret_like_tokens(&text);
    redacted.chars().take(ERROR_BODY_SNIPPET_LIMIT).collect()
}

/// 按候选端点拉取上游可用模型列表。
/// API Key 仅用于当次 `Authorization: Bearer` 头，绝不记录或回显。
pub fn fetch_models(upstream: &str, api_key: &str) -> Result<FetchModelsResult, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("请先输入或保存 API Key".to_string());
    }
    let candidates = candidate_urls(upstream)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(FETCH_TIMEOUT))
        .http_status_as_error(false)
        .max_redirects(5)
        .build()
        .into();

    let auth_header = format!("Bearer {key}");
    let mut last_err = String::new();
    for url in candidates {
        let req = ureq::http::Request::builder()
            .method("GET")
            .uri(&url)
            .header("Authorization", auth_header.as_str())
            .header("Accept", "application/json")
            .body(())
            .map_err(|e| {
                format!(
                    "构造请求失败：{}",
                    redact_secret_like_tokens(&e.to_string())
                )
            })?;

        let mut resp = match agent.run(req) {
            Ok(r) => r,
            Err(e) => {
                let msg = redact_secret_like_tokens(&e.to_string());
                last_err = format!("请求 {url} 失败：{msg}");
                continue;
            }
        };

        let status = resp.status().as_u16();
        let body = match read_limited_body(&mut resp, MAX_RESPONSE_BYTES) {
            Ok(b) => b,
            Err(e) => {
                last_err = redact_secret_like_tokens(&e);
                continue;
            }
        };

        if status == 401 || status == 403 {
            let detail = snippet_of(&body);
            return Err(if detail.is_empty() {
                format!("鉴权失败（HTTP {status}），请检查 API Key 是否有效")
            } else {
                format!("鉴权失败（HTTP {status}）：{detail}")
            });
        }
        if status == 404 || status == 405 {
            last_err = format!("{url} 返回 HTTP {status}");
            continue;
        }
        if status != 200 {
            let detail = snippet_of(&body);
            return Err(if detail.is_empty() {
                format!("拉取失败（HTTP {status}）")
            } else {
                format!("拉取失败（HTTP {status}）：{detail}")
            });
        }

        let mut models = parse_models_response(&body).map_err(|e| redact_secret_like_tokens(&e))?;
        let (metadata_available, metadata_enriched) =
            enrich_metadata_from_models_dev(&mut models, upstream);
        return Ok(FetchModelsResult {
            url_used: url,
            models,
            metadata_available,
            metadata_enriched,
        });
    }

    Err(if last_err.is_empty() {
        "未能从上游拉取到模型列表".to_string()
    } else {
        redact_secret_like_tokens(&last_err)
    })
}

const MODELS_DEV_URL: &str = "https://models.dev/api.json";
const MODELS_DEV_TIMEOUT: Duration = Duration::from_secs(10);
const MODELS_DEV_MAX_BYTES: u64 = 64 * 1024 * 1024;

fn upstream_provider_priority(upstream: &str) -> Vec<&'static str> {
    let host = upstream
        .split("://")
        .nth(1)
        .unwrap_or(upstream)
        .split('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host.contains("deepseek") {
        vec!["deepseek"]
    } else if host.contains("kimi") || host.contains("moonshot") {
        vec!["moonshotai", "moonshotai-cn", "kimi"]
    } else if host.contains("bigmodel") || host.contains("zhipu") || host.contains("z.ai") {
        vec!["zai", "zhipuai", "zhipuai-coding-plan"]
    } else if host.contains("openai") {
        vec!["openai"]
    } else if host.contains("dashscope") || host.contains("qwen") {
        vec!["alibaba", "qwen", "alibaba-cn"]
    } else if host.contains("anthropic") {
        vec!["anthropic"]
    } else {
        Vec::new()
    }
}

fn find_models_dev_entry<'a>(
    catalog: &'a Value,
    model_id: &str,
    upstream: &str,
) -> Option<&'a Value> {
    let obj = catalog.as_object()?;
    let mut providers: Vec<&str> = upstream_provider_priority(upstream);
    for key in obj.keys() {
        let k = key.as_str();
        if !providers.contains(&k) {
            providers.push(k);
        }
    }
    // 模型 ID 里可能自带 `provider/model` 前缀。
    let short_id = model_id.rsplit('/').next().unwrap_or(model_id);
    for pk in providers {
        let Some(models) = obj
            .get(pk)
            .and_then(|p| p.get("models"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        if let Some(entry) = models.get(model_id).or_else(|| models.get(short_id)) {
            return Some(entry);
        }
        for (k, entry) in models {
            if k.eq_ignore_ascii_case(model_id)
                || k.eq_ignore_ascii_case(short_id)
                || entry.get("id").and_then(Value::as_str).is_some_and(|id| {
                    id.eq_ignore_ascii_case(model_id) || id.eq_ignore_ascii_case(short_id)
                })
            {
                return Some(entry);
            }
        }
    }
    None
}

fn fill_empty_metadata(model: &mut FetchedModel, extra: ModelMetadata) {
    if model.context_window.is_none() {
        model.context_window = extra.context_window;
    }
    if model.supported_reasoning_levels.is_none() {
        model.supported_reasoning_levels = extra.supported_reasoning_levels;
    }
    if model.default_reasoning_level.is_none() {
        model.default_reasoning_level = extra.default_reasoning_level;
    }
    if model.input_modalities.is_none() {
        model.input_modalities = extra.input_modalities;
    }
}

fn is_metadata_complete(model: &FetchedModel) -> bool {
    model.context_window.is_some()
        && model.supported_reasoning_levels.is_some()
        && model.default_reasoning_level.is_some()
        && model.input_modalities.is_some()
}

const MODELS_DEV_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
const MODELS_DEV_MAX_STALE_SECS: u64 = 7 * 24 * 60 * 60;

fn models_dev_cache_path() -> std::path::PathBuf {
    std::env::temp_dir().join("cx-switch-models-dev-cache-v1.json")
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 读取缓存记录：返回 `(catalog, age_secs)`。
fn read_cached_models_dev(path: &std::path::Path, now: u64) -> Option<(Value, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let fetched_at = v.get("fetched_at")?.as_u64()?;
    let catalog = v.get("catalog")?.clone();
    if !catalog.is_object() {
        return None;
    }
    let age = now.saturating_sub(fetched_at);
    Some((catalog, age))
}

fn write_cached_models_dev(path: &std::path::Path, catalog: &Value, now: u64) {
    let payload = serde_json::json!({ "fetched_at": now, "catalog": catalog });
    if let Ok(text) = serde_json::to_string(&payload) {
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// TTL 内直接读本地缓存；过期才联网拉取；联网失败回退未过期的陈旧缓存（stale fallback）。
/// 返回 `(catalog, catalog_available)`。绝不向上游 models.dev 发送 API Key 或业务 URL。
fn load_models_dev_catalog_with_cache(
    cache_path: &std::path::Path,
    url: &str,
    now: u64,
) -> Option<Value> {
    let cached = read_cached_models_dev(cache_path, now);
    if let Some((catalog, age)) = &cached {
        if *age <= MODELS_DEV_CACHE_TTL_SECS {
            return Some(catalog.clone());
        }
    }
    match fetch_models_dev_catalog_from(url) {
        Ok(fresh) => {
            write_cached_models_dev(cache_path, &fresh, now);
            Some(fresh)
        }
        Err(err) => {
            log::debug!("models.dev 在线拉取失败，尝试 stale 缓存回退: {err}");
            cached.and_then(|(catalog, age)| {
                if age <= MODELS_DEV_MAX_STALE_SECS {
                    Some(catalog)
                } else {
                    None
                }
            })
        }
    }
}

fn fetch_models_dev_catalog_from(url: &str) -> Result<Value, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(MODELS_DEV_TIMEOUT))
        .http_status_as_error(true)
        .max_redirects(3)
        .build()
        .into();
    // 公开目录，绝不携带上游 API Key 或业务 Provider URL。
    let req = ureq::http::Request::builder()
        .method("GET")
        .uri(url)
        .header("Accept", "application/json")
        .header("User-Agent", "cx-switch")
        .body(())
        .map_err(|e| format!("请求构造失败: {e}"))?;
    let mut resp = agent
        .run(req)
        .map_err(|e| format!("models.dev 请求失败: {e}"))?;
    let mut buf = Vec::new();
    resp.body_mut()
        .as_reader()
        .take(MODELS_DEV_MAX_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("models.dev 读取失败: {e}"))?;
    if buf.len() as u64 > MODELS_DEV_MAX_BYTES {
        return Err("models.dev 响应超过安全上限".to_string());
    }
    serde_json::from_slice(&buf).map_err(|e| format!("models.dev JSON 解析失败: {e}"))
}

fn enrich_metadata_with_cache(
    models: &mut [FetchedModel],
    upstream: &str,
    cache_path: &std::path::Path,
    url: &str,
    now: u64,
) -> (bool, bool) {
    if models.is_empty() {
        return (true, false);
    }
    if models.iter().all(is_metadata_complete) {
        return (true, false);
    }
    match load_models_dev_catalog_with_cache(cache_path, url, now) {
        Some(catalog) => {
            let mut enriched = false;
            for model in models.iter_mut() {
                if is_metadata_complete(model) {
                    continue;
                }
                if let Some(entry) = find_models_dev_entry(&catalog, &model.id, upstream) {
                    let before = (
                        model.context_window.is_some(),
                        model.supported_reasoning_levels.is_some(),
                        model.default_reasoning_level.is_some(),
                        model.input_modalities.is_some(),
                    );
                    fill_empty_metadata(model, metadata_from_models_dev_entry(entry));
                    let after = (
                        model.context_window.is_some(),
                        model.supported_reasoning_levels.is_some(),
                        model.default_reasoning_level.is_some(),
                        model.input_modalities.is_some(),
                    );
                    if before != after {
                        enriched = true;
                    }
                }
            }
            (true, enriched)
        }
        None => (false, false),
    }
}

fn enrich_metadata_from_models_dev(models: &mut [FetchedModel], upstream: &str) -> (bool, bool) {
    enrich_metadata_with_cache(
        models,
        upstream,
        &models_dev_cache_path(),
        MODELS_DEV_URL,
        now_unix_secs(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    fn start_mock_server<F>(handler: F) -> (String, Arc<AtomicUsize>)
    where
        F: Fn(&str, &str) -> (u16, &'static str) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() || first.is_empty() {
                    continue;
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                let mut auth = String::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).is_err() || h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("authorization") {
                            auth = v.trim().to_string();
                        }
                    }
                }
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let (code, body) = handler(&path, &auth);
                let reason = match code {
                    200 => "OK",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    _ => "Error",
                };
                let mut stream = stream;
                let resp = format!(
                    "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), hits)
    }

    #[test]
    fn candidate_urls_cover_v1_plain_and_compat_subpath() {
        assert_eq!(
            candidate_urls("https://api.deepseek.com").unwrap(),
            vec![
                "https://api.deepseek.com/v1/models",
                "https://api.deepseek.com/models",
            ]
        );
        assert_eq!(
            candidate_urls("https://api.openai.com/v1/").unwrap(),
            vec!["https://api.openai.com/v1/models"]
        );
        assert_eq!(
            candidate_urls("https://api.kimi.com/coding/v1").unwrap(),
            vec![
                "https://api.kimi.com/coding/v1/models",
                "https://api.kimi.com/v1/models",
            ]
        );
    }

    #[test]
    fn parses_openai_data_and_filters_non_chat_and_dedups() {
        let body = br#"{
            "data": [
                {"id": "kimi-k3", "owned_by": "moonshot"},
                {"id": "kimi-k3", "owned_by": "dup"},
                {"id": "dall-e-x", "supported_endpoint_types": ["image-generation", "openai"]},
                {"id": "embed-1", "supported_endpoint_types": ["embeddings"]},
                {"id": "rerank-1", "supported_endpoint_types": ["jina-rerank"]},
                {"id": "video-1", "supported_endpoint_types": ["openai-video"]},
                {"id": "deepseek-flash", "owned_by": "deepseek", "supported_endpoint_types": ["openai"]}
            ],
            "models": "unexpected-shape-must-not-break-data"
        }"#;
        let models = parse_models_response(body).unwrap();
        assert_eq!(
            models,
            vec![
                FetchedModel {
                    id: "deepseek-flash".to_string(),
                    owned_by: Some("deepseek".to_string()),
                    context_window: None,
                    supported_reasoning_levels: None,
                    default_reasoning_level: None,
                    input_modalities: None,
                },
                FetchedModel {
                    id: "kimi-k3".to_string(),
                    owned_by: Some("moonshot".to_string()),
                    context_window: None,
                    supported_reasoning_levels: None,
                    default_reasoning_level: None,
                    input_modalities: None,
                },
            ]
        );
    }

    #[test]
    fn parses_glm_catalog_models_slug_and_id_fallback() {
        let body = br#"{
            "models": [
                {"slug": "glm-5.4"},
                {"id": "glm-5.3"},
                {"slug": ""},
                "not-an-object"
            ]
        }"#;
        let models = parse_models_response(body).unwrap();
        let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["glm-5.3", "glm-5.4"]);
    }

    #[test]
    fn missing_key_fails_closed() {
        let err = fetch_models("https://api.deepseek.com", "   ").unwrap_err();
        assert!(err.contains("API Key"), "{err}");
    }

    #[test]
    fn falls_back_from_coding_subpath_to_origin_v1_models() {
        let (base, hits) = start_mock_server(|path, auth| {
            assert_eq!(auth, "Bearer sk-synthetic-fetch-1234");
            if path == "/coding/v1/models" {
                (404, r#"{"error":"not found"}"#)
            } else if path == "/v1/models" {
                (200, r#"{"data":[{"id":"k3.1-pro","owned_by":"kimi"}]}"#)
            } else {
                (404, "")
            }
        });
        let res = fetch_models(&format!("{base}/coding/v1"), "sk-synthetic-fetch-1234").unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(res.url_used, format!("{base}/v1/models"));
        assert_eq!(res.models.len(), 1);
        assert_eq!(res.models[0].id, "k3.1-pro");
    }

    #[test]
    fn stops_immediately_on_401_and_redacts_echoed_key() {
        let secret = "sk-synthetic-secret-leaked-9999";
        let (base, hits) = start_mock_server(|_path, _auth| {
            (
                401,
                r#"{"error":{"message":"bad key sk-synthetic-secret-leaked-9999"}}"#,
            )
        });
        let err = fetch_models(&format!("{base}/coding/v1"), secret).unwrap_err();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "401 必须立即中止不得重试其他端点"
        );
        assert!(err.contains("401"), "{err}");
        assert!(
            !err.contains("secret-leaked-9999"),
            "错误信息必须脱敏：{err}"
        );
    }
    #[test]
    fn parses_metadata_fields_and_merges_duplicates_without_overwriting() {
        let body = br#"{
            "models": [
                {
                    "slug": "m1",
                    "context_window": 128000,
                    "default_reasoning_level": "high",
                    "input_modalities": ["text"]
                },
                {
                    "slug": "m1",
                    "context_window": 64000,
                    "supported_reasoning_levels": ["low", "medium", {"effort": "high"}]
                },
                {"id": "m2", "inputModalities": ["text", "image"]}
            ]
        }"#;
        let models = parse_models_response(body).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].context_window, Some(128000));
        assert_eq!(models[0].default_reasoning_level.as_deref(), Some("high"));
        assert_eq!(
            models[0].supported_reasoning_levels.as_deref(),
            Some(&["low".to_string(), "medium".to_string(), "high".to_string()][..])
        );
        assert_eq!(
            models[0].input_modalities.as_deref(),
            Some(&["text".to_string()][..])
        );
        assert_eq!(models[1].context_window, None);
        assert_eq!(
            models[1].input_modalities.as_deref(),
            Some(&["text".to_string(), "image".to_string()][..])
        );
    }

    #[test]
    fn models_dev_enrichment_fills_only_empty_fields_and_handles_effort_options() {
        let catalog = serde_json::json!({
            "deepseek": {
                "models": {
                    "deepseek-flash": {
                        "id": "deepseek-flash",
                        "limit": {"context": 128000, "output": 8192},
                        "modalities": {"input": ["text"]},
                        "reasoning_options": [{"type": "toggle"}]
                    }
                }
            },
            "openai": {
                "models": {
                    "gpt-5.1": {
                        "id": "gpt-5.1",
                        "limit": {"context": 400000},
                        "modalities": {"input": ["text", "image"]},
                        "reasoning_options": [{"type": "effort", "values": ["none", "low", "medium", "high"]}]
                    }
                }
            }
        });
        let mut models = [
            FetchedModel {
                id: "deepseek-flash".into(),
                owned_by: None,
                context_window: Some(64000),
                supported_reasoning_levels: None,
                default_reasoning_level: None,
                input_modalities: None,
            },
            FetchedModel {
                id: "gpt-5.1".into(),
                owned_by: None,
                context_window: None,
                supported_reasoning_levels: None,
                default_reasoning_level: None,
                input_modalities: None,
            },
        ];
        for m in models.iter_mut() {
            if let Some(entry) = find_models_dev_entry(&catalog, &m.id, "https://api.deepseek.com")
            {
                fill_empty_metadata(m, metadata_from_models_dev_entry(entry));
            }
        }
        assert_eq!(
            models[0].context_window,
            Some(64000),
            "上游已给的非空字段不得被覆盖"
        );
        assert_eq!(
            models[0].input_modalities.as_deref(),
            Some(&["text".to_string()][..])
        );
        assert_eq!(models[1].context_window, Some(400000));
        assert_eq!(models[1].default_reasoning_level.as_deref(), Some("high"));
        assert_eq!(
            models[1].input_modalities.as_deref(),
            Some(&["text".to_string(), "image".to_string()][..])
        );
    }
    #[test]
    fn models_dev_cache_ttl_hit_and_stale_fallback_and_offline_failure() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let body = r#"{"deepseek":{"models":{"deepseek-flash":{"id":"deepseek-flash","limit":{"context":128000},"modalities":{"input":["text"]}}},"catalog-unavailable-model":{"limit":{"context":1}}}}"#;
        let body = body.to_string();
        let (base, _) = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let body_bg = body.clone();
            let hits_bg = hits_clone.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    use std::io::Read as _;
                    let mut head = [0u8; 256];
                    let _ = stream.read(&mut head);
                    hits_bg.fetch_add(1, Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_bg}",
                        body_bg.len()
                    );
                    let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
                }
            });
            (format!("http://{addr}"), ())
        };
        let url = format!("{base}/api.json");
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("models-dev-cache.json");
        let mk = || {
            vec![FetchedModel {
                id: "deepseek-flash".into(),
                owned_by: None,
                context_window: None,
                supported_reasoning_levels: None,
                default_reasoning_level: None,
                input_modalities: None,
            }]
        };

        // 1) 首次无缓存：联网拉取并写入缓存，实际补到字段。
        let mut m1 = mk();
        let (avail1, enr1) =
            enrich_metadata_with_cache(&mut m1, "https://api.deepseek.com", &cache, &url, 10_000);
        assert!(avail1 && enr1);
        assert_eq!(m1[0].context_window, Some(128000));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 2) TTL 内：不发起网络请求（传一个不可达 URL 也成功）。
        let mut m2 = mk();
        let (avail2, enr2) = enrich_metadata_with_cache(
            &mut m2,
            "https://api.deepseek.com",
            &cache,
            "http://127.0.0.1:1/api.json",
            10_100,
        );
        assert!(avail2 && enr2);
        assert_eq!(m2[0].context_window, Some(128000));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "TTL 内不得重复下载 api.json"
        );

        // 3) 超过 TTL 且网络不可达：stale 缓存回退仍可用。
        let later = 10_000 + MODELS_DEV_CACHE_TTL_SECS + 3600;
        let mut m3 = mk();
        let (avail3, enr3) = enrich_metadata_with_cache(
            &mut m3,
            "https://api.deepseek.com",
            &cache,
            "http://127.0.0.1:1/api.json",
            later,
        );
        assert!(avail3 && enr3, "stale 回退必须可用");
        assert_eq!(m3[0].context_window, Some(128000));

        // 4) 完全无缓存且网络失败：目录不可用、不补字段、不 panic。
        let mut m4 = mk();
        let empty_cache = dir.path().join("missing-cache.json");
        let (avail4, enr4) = enrich_metadata_with_cache(
            &mut m4,
            "https://api.deepseek.com",
            &empty_cache,
            "http://127.0.0.1:1/api.json",
            10_000,
        );
        assert!(!avail4 && !enr4);
        assert_eq!(m4[0].context_window, None);
    }
    #[test]
    fn ipc_serialized_keys_match_frontend_types() {
        let model = FetchedModel {
            id: "m1".into(),
            owned_by: Some("owner".into()),
            context_window: Some(128000),
            supported_reasoning_levels: Some(vec!["low".into(), "high".into()]),
            default_reasoning_level: Some("high".into()),
            input_modalities: Some(vec!["text".into()]),
        };
        let v = serde_json::to_value(&model).unwrap();
        for key in [
            "id",
            "ownedBy",
            "contextWindow",
            "supportedReasoningLevels",
            "defaultReasoningLevel",
            "inputModalities",
        ] {
            assert!(v.get(key).is_some(), "缺少前端字段 {key}: {v}");
        }
        assert!(v.get("owned_by").is_none());
        assert!(v.get("context_window").is_none());

        let res = FetchModelsResult {
            url_used: "http://127.0.0.1/v1/models".into(),
            models: vec![model],
            metadata_available: true,
            metadata_enriched: true,
        };
        let rv = serde_json::to_value(&res).unwrap();
        assert!(
            rv.get("url_used").is_some(),
            "url_used 必须保持原键名: {rv}"
        );
        assert!(rv.get("metadataAvailable") == Some(&serde_json::Value::Bool(true)));
        assert!(rv.get("metadataEnriched") == Some(&serde_json::Value::Bool(true)));
        assert!(rv.get("metadata_available").is_none());
        assert_eq!(rv["models"][0]["ownedBy"], "owner");
    }
}
