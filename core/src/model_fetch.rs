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
}

/// 拉取结果（含实际命中的候选 URL，不含任何凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchModelsResult {
    pub url_used: String,
    pub models: Vec<FetchedModel>,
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
    let mut map: BTreeMap<String, Option<String>> = BTreeMap::new();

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
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            map.entry(id).or_insert(owned_by);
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
                map.entry(id.to_string()).or_insert(owned_by);
            }
        }
    } else {
        return Err("响应中未找到 data 或 models 列表".to_string());
    }

    Ok(map
        .into_iter()
        .map(|(id, owned_by)| FetchedModel { id, owned_by })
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

        let models = parse_models_response(&body).map_err(|e| redact_secret_like_tokens(&e))?;
        return Ok(FetchModelsResult {
            url_used: url,
            models,
        });
    }

    Err(if last_err.is_empty() {
        "未能从上游拉取到模型列表".to_string()
    } else {
        redact_secret_like_tokens(&last_err)
    })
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
                },
                FetchedModel {
                    id: "kimi-k3".to_string(),
                    owned_by: Some("moonshot".to_string()),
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
}
