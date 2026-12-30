//! HTTP 服务：纯聚合模型路由、请求改写、托管 Key 注入与转发（含 SSE 逐块回传）。
//!
//! 严格保留三个入口：
//!
//! - `GET /health` → 版本、入口状态与脱敏统计；
//! - `GET /v1/models` → Codex 模型目录 `{ "models": [...] }`（按 `entry_order` 输出，仅含启用入口）；
//! - 其余请求 → 必须携带 JSON `body.model = hcy-<entry_key>/<real_model>`，
//!   命中后执行实时改写、剥离入站凭据并注入受控 API Key 转发（缺 Key / 畸形 / 未登记一律 fail closed）。
//!
//! 服务端是刻意手写的最小 HTTP/1.1 实现（线程/连接、连接内串行、保活），
//! 因为 SSE 要求每块写出后立即 flush——通用框架的用户态缓冲会把流式响应整段憋住。

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};

use crate::config::{parse_aggregated_model, ResolvedConfig, Route};
use crate::logging::LogHealth;
use crate::rewrite::{rewrite_request_body_with_options, RewriteOptions, RewriteReport};

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const READ_TIMEOUT: Duration = Duration::from_secs(900);
pub const READ_CHUNK: usize = 32 * 1024;
pub const ERROR_BODY_LIMIT: usize = 256 * 1024;
pub const ERROR_LOG_LIMIT: usize = 400;
/// 入站请求体安全上限（128 MiB，高于默认 50 MB 图片瘦身阈值并留足余量）。
pub const MAX_REQUEST_BODY_BYTES: usize = 128 * 1024 * 1024;
/// 并发活跃连接数上限（防失控线程膨胀）。
pub const MAX_CONCURRENT_CONNS: usize = 128;
const MAX_LINE: usize = 64 * 1024;
const MAX_HEADERS: usize = 100;

static BEARER_REDACT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)bearer\s+[A-Za-z0-9._\-]+").unwrap());
static SK_REDACT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"sk-[A-Za-z0-9_\-]{8,}").unwrap());
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
];
/// 命中聚合模型 `hcy-*` 转往第三方入口时，必须剥离可能携带官方身份或旧凭据的请求头。
const AGGREGATED_STRIP_HEADERS: [&str; 4] = [
    "authorization",
    "chatgpt-account-id",
    "x-api-key",
    "api-key",
];

/// 运行期计数（供 /health 与日志使用，不记录任何正文）。
///
/// `clients` 按请求头 `originator` 归类（Codex CLI 是 `codex_exec`，桌面端是
/// `codex_app` 之类），用来回答"这次的请求到底是不是桌面端发出来的"。
pub struct Stats {
    started_at: Instant,
    inner: Mutex<StatsInner>,
}

/// 按入口（`entry_key`）维度的脱敏统计（不含正文与凭据）。
#[derive(Debug, Default, Clone, Serialize)]
pub struct EntryStats {
    pub requests: u64,
    pub rewritten_requests: u64,
    pub status_4xx: u64,
    pub status_5xx: u64,
    pub upstream_errors: u64,
    pub last_request_ms: u64,
    pub last_error_status: Option<u16>,
    pub last_error_summary: Option<String>,
}

#[derive(Default)]
struct StatsInner {
    requests: u64,
    rewritten_requests: u64,
    orphan_outputs: u64,
    tool_rounds_repaired: u64,
    empty_function_names_normalized: u64,
    empty_messages_dropped: u64,
    empty_parts_stripped: u64,
    agent_messages_normalized: u64,
    empty_reasoning_dropped: u64,
    unverifiable_encrypted_content_stripped: u64,
    web_search_noted: u64,
    web_search_dropped: u64,
    web_search_normalized: u64,
    /// 超大图片条目被瘦身（base64 → 占位文本）的条数。
    images_slimmed: u64,
    image_tool_results_text_only: u64,
    upstream_errors: u64,
    clients: HashMap<String, u64>,
    /// 最近一次转发请求的时间（epoch 毫秒）；0 = 还没有流量。供托盘活动闪烁用。
    last_request_ms: u64,
    /// 最近一次有响应字节流过的时间（epoch 毫秒）；0 = 还没有。token 流出 = Agent 在工作。
    last_activity_ms: u64,
    /// 按入口维度的脱敏统计与最近错误摘要。
    entry_stats: HashMap<String, EntryStats>,
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

impl Stats {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            inner: Mutex::new(StatsInner::default()),
        }
    }

    pub fn record_client(&self, originator: &str) {
        let mut g = self.inner.lock().unwrap();
        let key = if originator.is_empty() {
            "(未标注)"
        } else {
            originator
        };
        *g.clients.entry(key.to_string()).or_insert(0) += 1;
    }

    pub fn record(&self, report: &RewriteReport) {
        self.record_for_entry(None, report);
    }

    pub fn record_for_entry(&self, entry_key: Option<&str>, report: &RewriteReport) {
        let mut g = self.inner.lock().unwrap();
        g.requests += 1;
        let now = now_ms();
        g.last_request_ms = now;
        g.last_activity_ms = now;
        let changed = report.changed();
        if changed {
            g.rewritten_requests += 1;
        }
        if let Some(key) = entry_key {
            let entry = g.entry_stats.entry(key.to_string()).or_default();
            entry.requests += 1;
            entry.last_request_ms = now;
            if changed {
                entry.rewritten_requests += 1;
            }
        }
        g.orphan_outputs += report.orphan_outputs as u64;
        g.tool_rounds_repaired += report.tool_rounds_repaired as u64;
        g.empty_function_names_normalized += report.empty_function_names_normalized as u64;
        g.empty_messages_dropped += report.empty_messages_dropped as u64;
        g.empty_parts_stripped += report.empty_parts_stripped as u64;
        g.agent_messages_normalized += report.agent_messages_normalized as u64;
        g.empty_reasoning_dropped += report.empty_reasoning_dropped as u64;
        g.unverifiable_encrypted_content_stripped +=
            report.unverifiable_encrypted_content_stripped as u64;
        g.web_search_noted += report.web_search_noted as u64;
        g.web_search_dropped += report.web_search_dropped as u64;
        g.web_search_normalized += report.web_search_normalized as u64;
        g.images_slimmed += report.images_slimmed as u64;
        g.image_tool_results_text_only += report.image_tool_results_text_only as u64;
    }

    /// 记录按入口维度的 HTTP 4xx/5xx 与最近脱敏错误摘要。
    pub fn record_entry_status(&self, entry_key: &str, status: u16, summary: Option<&str>) {
        if status < 400 {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let entry = g.entry_stats.entry(entry_key.to_string()).or_default();
        if status >= 500 {
            entry.status_5xx += 1;
        } else {
            entry.status_4xx += 1;
        }
        entry.last_error_status = Some(status);
        if let Some(s) = summary.filter(|s| !s.is_empty()) {
            entry.last_error_summary = Some(redact_secret_like_tokens(s));
        }
    }

    /// 转发响应字节时调用（pump 每块一次）：Agent 正在输出的信号。
    pub fn record_activity(&self) {
        self.inner.lock().unwrap().last_activity_ms = now_ms();
    }

    /// 最近一次活动时间（供托盘闪烁，避免重复构造 snapshot）。
    pub fn last_activity_ms(&self) -> u64 {
        self.inner.lock().unwrap().last_activity_ms
    }

    pub fn record_upstream_error(&self) {
        self.inner.lock().unwrap().upstream_errors += 1;
    }

    pub fn record_entry_upstream_error(&self, entry_key: &str, summary: &str) {
        let mut g = self.inner.lock().unwrap();
        g.upstream_errors += 1;
        let entry = g.entry_stats.entry(entry_key.to_string()).or_default();
        entry.upstream_errors += 1;
        entry.status_5xx += 1;
        entry.last_error_status = Some(502);
        entry.last_error_summary = Some(redact_secret_like_tokens(summary));
    }

    pub fn snapshot(&self) -> Value {
        let g = self.inner.lock().unwrap();
        json!({
            "version": VERSION,
            "uptime_seconds": (self.started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            "requests": g.requests,
            "rewritten_requests": g.rewritten_requests,
            "orphan_outputs": g.orphan_outputs,
            "tool_rounds_repaired": g.tool_rounds_repaired,
            "empty_function_names_normalized": g.empty_function_names_normalized,
            "empty_messages_dropped": g.empty_messages_dropped,
            "empty_parts_stripped": g.empty_parts_stripped,
            "agent_messages_normalized": g.agent_messages_normalized,
            "empty_reasoning_dropped": g.empty_reasoning_dropped,
            "unverifiable_encrypted_content_stripped": g.unverifiable_encrypted_content_stripped,
            "web_search_noted": g.web_search_noted,
            "web_search_dropped": g.web_search_dropped,
            "web_search_normalized": g.web_search_normalized,
            "images_slimmed": g.images_slimmed,
            "image_tool_results_text_only": g.image_tool_results_text_only,
            "upstream_errors": g.upstream_errors,
            "clients": g.clients,
            "last_request_ms": g.last_request_ms,
            "last_activity_ms": g.last_activity_ms,
            "entry_stats": g.entry_stats,
        })
    }
}

/// 脱敏、过滤控制字符并截断日志字段，防止日志注入或误记录敏感内容。
fn sanitize_log_field(raw: &str, max_chars: usize) -> String {
    let redacted = redact_secret_like_tokens(raw);
    let cleaned: String = redacted
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max_chars).collect()
}

/// 格式化纯聚合拒收日志行（仅含方法、路径、状态码、错误码与脱敏截断后的模型标识）。
pub fn format_reject_log_line(
    method: &str,
    path: &str,
    status: u16,
    code: &str,
    model: Option<&str>,
) -> String {
    let safe_path = sanitize_log_field(path, 120);
    let safe_model = model
        .map(|m| sanitize_log_field(m, 80))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "-".to_string());
    format!(
        "聚合请求拒收 method={method} path={safe_path} status={status} code={code} model={safe_model}"
    )
}

#[allow(clippy::too_many_arguments)]
fn reject_aggregated(
    stream: &mut TcpStream,
    req: &Request,
    path: &str,
    status: u16,
    error_type: &str,
    code: &str,
    message: impl AsRef<str>,
    model: Option<&str>,
) -> io::Result<bool> {
    log::warn!(
        "{}",
        format_reject_log_line(&req.method, path, status, code, model)
    );
    send_json(
        stream,
        status,
        json!({
            "error": {
                "type": error_type,
                "code": code,
                "message": message.as_ref(),
            }
        }),
        true,
    )?;
    Ok(false)
}

/// 脱敏错误摘要中的潜在凭据形态（Bearer token、`sk-*`），防止上游错误体回显 Key。
pub fn redact_secret_like_tokens(text: &str) -> String {
    let masked = BEARER_REDACT_RE.replace_all(text, "Bearer ***");
    let masked = SK_REDACT_RE.replace_all(&masked, "sk-***");
    let collapsed: String = masked.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(ERROR_LOG_LIMIT).collect()
}

/// 把上游错误体压成一行脱敏摘要（优先取 `error.message`），供日志与面板定位 4xx/5xx 原因。
pub fn summarize_error_body(body: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(body).into_owned();
    if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
        if let Some(m) = parsed
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
        {
            text = m.to_string();
        } else if let Some(m) = parsed.get("message").and_then(Value::as_str) {
            text = m.to_string();
        }
    }
    redact_secret_like_tokens(&text)
}

/// 一个解析完的入站请求。
struct Request {
    method: String,
    target: String, // path + ?query
    version10: bool,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&lower))
            .map(|(_, v)| v.as_str())
    }
}

fn read_line_limited<R: BufRead>(r: &mut R) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        match r.read(&mut byte) {
            Ok(0) => {
                if buf.is_empty() {
                    return Ok(None);
                }
                break;
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if byte[0] != b'\r' {
                    buf.push(byte[0]);
                }
                if buf.len() > MAX_LINE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "header line too long",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "header not utf-8"))
}

enum ReadError {
    PayloadTooLarge(usize),
    Io(io::Error),
}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn read_chunked_limited<R: BufRead>(r: &mut R, max_bytes: usize) -> Result<Vec<u8>, ReadError> {
    let mut out = Vec::new();
    loop {
        let line = read_line_limited(r)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "chunked eof"))?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
        if size == 0 {
            //  trailer（可能多行）读到空行
            loop {
                match read_line_limited(r)? {
                    None => break,
                    Some(l) if l.is_empty() => break,
                    _ => {}
                }
            }
            break;
        }
        if out.len().saturating_add(size) > max_bytes {
            return Err(ReadError::PayloadTooLarge(max_bytes));
        }
        let mut chunk = vec![0u8; size];
        r.read_exact(&mut chunk)?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        r.read_exact(&mut crlf)?;
    }
    Ok(out)
}

/// 解析一个请求；连接关闭/对端 EOF 返回 Ok(None)。
fn read_request<R: BufRead>(r: &mut R) -> Result<Option<Request>, ReadError> {
    let Some(line) = read_line_limited(r)? else {
        return Ok(None);
    };
    if line.is_empty() {
        return Ok(None);
    }
    let mut parts = line.splitn(3, ' ');
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let version = parts.next().unwrap_or("");
    if method.is_empty() || !version.starts_with("HTTP/") {
        return Err(ReadError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad request line",
        )));
    }
    let version10 = version == "HTTP/1.0";
    let mut headers = Vec::new();
    loop {
        let Some(l) = read_line_limited(r)? else {
            return Err(ReadError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "eof in headers",
            )));
        };
        if l.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(ReadError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many headers",
            )));
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut stub = Request {
        method,
        target,
        version10,
        headers,
        body: Vec::new(),
    };
    let body = if stub
        .header("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        read_chunked_limited(r, MAX_REQUEST_BODY_BYTES)?
    } else if let Some(cl_raw) = stub.header("content-length") {
        let length: usize = cl_raw.parse().map_err(|_| {
            ReadError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid content-length",
            ))
        })?;
        if length > MAX_REQUEST_BODY_BYTES {
            return Err(ReadError::PayloadTooLarge(MAX_REQUEST_BODY_BYTES));
        }
        let mut b = vec![0u8; length];
        r.read_exact(&mut b)?;
        b
    } else {
        Vec::new()
    };
    stub.body = body;
    Ok(Some(stub))
}

fn reason_of(status: u16) -> String {
    ureq::http::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason().map(str::to_string))
        .unwrap_or_else(|| status.to_string())
}

fn write_head<W: Write>(w: &mut W, status: u16, headers: &[(String, String)]) -> io::Result<()> {
    write!(w, "HTTP/1.1 {status} {}\r\n", reason_of(status))?;
    for (k, v) in headers {
        write!(w, "{k}: {v}\r\n")?;
    }
    write!(w, "\r\n")?;
    w.flush()
}

fn send_json(stream: &mut TcpStream, status: u16, payload: Value, close: bool) -> io::Result<()> {
    let raw = serde_json::to_string(&payload)
        .unwrap_or_else(|_| "{}".to_string())
        .into_bytes();
    let mut headers = vec![
        (
            "Content-Type".to_string(),
            "application/json; charset=utf-8".to_string(),
        ),
        ("Content-Length".to_string(), raw.len().to_string()),
    ];
    if close {
        headers.push(("Connection".to_string(), "close".to_string()));
    }
    write_head(stream, status, &headers)?;
    stream.write_all(&raw)?;
    stream.flush()
}

/// 把上游响应逐块回写给客户端（SSE 关键路径：每块写完立刻 flush）。
fn pump<W: Write>(
    mut reader: ureq::BodyReader<'static>,
    w: &mut W,
    chunked: bool,
    stats: &Stats,
) -> io::Result<()> {
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => break,
            Err(e) => return Err(e),
        };
        if chunked {
            write!(w, "{n:x}\r\n")?;
            w.write_all(&buf[..n])?;
            write!(w, "\r\n")?;
        } else {
            w.write_all(&buf[..n])?;
        }
        w.flush()?;
        stats.record_activity();
    }
    if chunked {
        write!(w, "0\r\n\r\n")?;
        w.flush()?;
    }
    Ok(())
}

/// 拼接上游 URL，避免 `{upstream}/v1` + `/v1/responses` 产生重复 `/v1/v1`。
fn join_upstream_url(upstream: &str, rest: &str) -> String {
    let base = upstream.trim_end_matches('/');
    let mut normalized = if rest.starts_with('/') {
        rest.to_string()
    } else {
        format!("/{rest}")
    };
    if base.ends_with("/v1")
        && (normalized == "/v1" || normalized.starts_with("/v1/") || normalized.starts_with("/v1?"))
    {
        let stripped = &normalized[3..];
        normalized = if stripped.is_empty() {
            "/".to_string()
        } else if stripped.starts_with('?') {
            format!("/{stripped}")
        } else {
            stripped.to_string()
        };
    }
    format!("{base}{normalized}")
}

/// 运行期入口托管密钥内存表（entry_key → 明文 API Key；绝不落盘、不进日志、不回显）。
pub type EntrySecrets = Arc<Mutex<HashMap<String, String>>>;

/// 池化密钥内存表：entry_key → (key_id → 明文)。`default` 与旧 `entry_secrets` 同步维护。
type EntryKeySecrets = Arc<Mutex<HashMap<String, HashMap<String, String>>>>;
type RecentKeyUsageSlot = Arc<Mutex<Option<Arc<crate::recent_key_usage::RecentKeyUsageStore>>>>;

struct Ctx {
    config: ResolvedConfig,
    stats: Arc<Stats>,
    agent: ureq::Agent,
    entry_secrets: EntrySecrets,
    entry_key_secrets: EntryKeySecrets,
    key_pool: Arc<Mutex<crate::key_pool::SharedKeyPool>>,
    log_health: Option<Arc<LogHealth>>,
    recent_key_usage: RecentKeyUsageSlot,
}

fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 单次上游请求：复用鉴权头剥离与托管 Authorization 替换，统计与日志不含正文或密钥。
#[allow(clippy::too_many_arguments)]
fn run_upstream_once(
    ctx: &Ctx,
    route: &Route,
    path: &str,
    req: &Request,
    url: &str,
    key_plain: &str,
    outgoing: &[u8],
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let override_auth = format!("Bearer {key_plain}");
    let mut builder = ureq::http::Request::builder()
        .method(req.method.as_str())
        .uri(url);
    for (k, v) in &req.headers {
        let lower = k.to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) || lower == "host" || lower == "content-length" {
            continue;
        }
        if AGGREGATED_STRIP_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        builder = builder.header(k, v);
    }
    builder = builder.header("Authorization", override_auth.as_str());
    let upstream_req = builder.body(outgoing.to_vec()).map_err(|e| {
        let summary = format!("构造上游请求失败：{e}");
        ctx.stats.record_entry_upstream_error(&route.name, &summary);
        e.to_string()
    })?;
    ctx.agent.run(upstream_req).map_err(|e| {
        let summary = format!("上游连接失败：{e}");
        ctx.stats.record_entry_upstream_error(&route.name, &summary);
        log::warn!(
            "upstream 转发失败 route={} path={} err={}",
            route.name,
            path,
            redact_secret_like_tokens(&e.to_string())
        );
        e.to_string()
    })
}

fn send_upstream_connect_error(stream: &mut TcpStream, detail: &str) -> io::Result<bool> {
    send_json(
        stream,
        502,
        json!({"error": "upstream error", "detail": redact_secret_like_tokens(detail)}),
        true,
    )?;
    Ok(false)
}

/// 与配置层一致的 label 规则：label 为空时 `default` 用“默认 Key”，其余用 `keyId`。
fn key_label_for(keys_meta: &[crate::config::EntryKeyMeta], key_id: &str) -> String {
    keys_meta
        .iter()
        .find(|k| k.id == key_id)
        .map(|k| {
            let label = k.label.trim();
            if label.is_empty() {
                if k.id == "default" {
                    "默认 Key".to_string()
                } else {
                    k.id.clone()
                }
            } else {
                label.chars().take(64).collect()
            }
        })
        .unwrap_or_else(|| key_id.to_string())
}

/// 仅在确认拿到上游响应（非连接失败、非中途切换）后调用：记录最终使用的 Key label。
fn record_recent_key_label(ctx: &Ctx, body: &Value, entry_key: &str, label: &str) {
    let Some(thread_id) = crate::recent_key_usage::task_uuid_from_body(body) else {
        return;
    };
    let store = ctx.recent_key_usage.lock().unwrap().clone();
    if let Some(store) = store {
        store.record(&thread_id, entry_key, label, now_epoch_ms());
    }
}

/// 原样转发上游响应（头部/流式/小错误摘要规则与原单 Key 路径完全一致）。
#[allow(clippy::too_many_arguments)]
fn forward_response_to_client(
    stream: &mut TcpStream,
    req: &Request,
    ctx: &Ctx,
    route: &Route,
    path: &str,
    resp: ureq::http::Response<ureq::Body>,
    report: &crate::rewrite::RewriteReport,
    outgoing_len: usize,
    originator: &str,
    started: Instant,
) -> io::Result<bool> {
    let status = resp.status().as_u16();
    let length: Option<usize> = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());

    let resp_hdrs = resp_headers(&resp);
    let small_error = status >= 400 && length.is_some_and(|l| l <= ERROR_BODY_LIMIT);
    if small_error {
        let mut body_bytes = Vec::new();
        let mut reader = resp.into_body().into_reader();
        let _ = reader.read_to_end(&mut body_bytes);
        return send_buffered_body(stream, req, ctx, route, status, resp_hdrs, body_bytes);
    }
    if status >= 400 {
        ctx.stats.record_entry_status(&route.name, status, None);
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for (k, v) in resp_hdrs {
        let lower = k.to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) || lower == "content-length" {
            continue;
        }
        headers.push((k, v));
    }
    let chunked = length.is_none();
    if chunked {
        headers.push(("Transfer-Encoding".to_string(), "chunked".to_string()));
    } else {
        headers.push(("Content-Length".to_string(), length.unwrap().to_string()));
    }
    write_head(stream, status, &headers)?;
    let is_head = req.method.eq_ignore_ascii_case("HEAD");
    if !is_head {
        if let Err(e) = pump(resp.into_body().into_reader(), stream, chunked, &ctx.stats) {
            log::debug!("client disconnected while streaming {path}: {e}");
        }
    }

    log_request_complete(
        req,
        route,
        path,
        status,
        originator,
        req.body.len(),
        outgoing_len,
        report,
        started,
    );
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn log_request_complete(
    req: &Request,
    route: &Route,
    path: &str,
    status: u16,
    originator: &str,
    in_bytes: usize,
    out_bytes: usize,
    report: &crate::rewrite::RewriteReport,
    started: Instant,
) {
    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
    log::info!(
        "{} {} route={} originator={} status={} {:.0}ms bytes={}->{} orphan={} tool={} empty_msg={} empty_part={} empty_rs={} enc_strip={} note={} drop={} normalize={} agent_msg={} img_slim={} img_text={} empty_fn={}",
        req.method,
        path,
        route.name,
        if originator.is_empty() { "(未标注)" } else { originator },
        status,
        elapsed,
        in_bytes,
        out_bytes,
        report.orphan_outputs,
        report.tool_rounds_repaired,
        report.empty_messages_dropped,
        report.empty_parts_stripped,
        report.empty_reasoning_dropped,
        report.unverifiable_encrypted_content_stripped,
        report.web_search_noted,
        report.web_search_dropped,
        report.web_search_normalized,
        report.agent_messages_normalized,
        report.images_slimmed,
        report.image_tool_results_text_only,
        report.empty_function_names_normalized,
    );
    if !report.notes.is_empty() {
        log::info!("route={} 备注：{}", route.name, report.notes.join("; "));
    }
}

/// 发送已读入内存的响应体（用于非配额 429 原样回传或全部冷却时回传原始配额错误）。
fn send_buffered_body(
    stream: &mut TcpStream,
    req: &Request,
    ctx: &Ctx,
    route: &Route,
    status: u16,
    resp_hdrs: Vec<(String, String)>,
    body_bytes: Vec<u8>,
) -> io::Result<bool> {
    let summary = summarize_error_body(&body_bytes);
    ctx.stats
        .record_entry_status(&route.name, status, Some(&summary));
    let mut headers: Vec<(String, String)> = Vec::new();
    for (k, v) in resp_hdrs {
        let lower = k.to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) || lower == "content-length" {
            continue;
        }
        headers.push((k, v));
    }
    headers.push(("Content-Length".to_string(), body_bytes.len().to_string()));
    write_head(stream, status, &headers)?;
    if !req.method.eq_ignore_ascii_case("HEAD") {
        stream.write_all(&body_bytes)?;
    }
    stream.flush()?;
    if !summary.is_empty() {
        log::warn!(
            "上游 {status} route={} path={}：{summary}",
            route.name,
            req.target
        );
    }
    Ok(true)
}

/// 多 Key 池转发：稳定映射 + 明确配额错误且未向客户端发字节时最多换 Key 重试一次。
#[allow(clippy::too_many_arguments)]
fn forward_pool_request(
    stream: &mut TcpStream,
    req: &Request,
    ctx: &Ctx,
    route: &Route,
    model_str: &str,
    real_model: &str,
    parsed_body: &serde_json::Value,
    path: &str,
    url: &str,
    outgoing: &[u8],
    report: &crate::rewrite::RewriteReport,
    originator: &str,
    started: Instant,
) -> io::Result<bool> {
    use crate::key_pool::SelectParams;
    use std::collections::HashSet;

    let shared_pool = ctx.key_pool.lock().unwrap().clone();
    let configured_key_ids: HashSet<String> = ctx
        .entry_key_secrets
        .lock()
        .unwrap()
        .get(&route.name)
        .map(|m| {
            m.iter()
                .filter(|(_, v)| !v.trim().is_empty())
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();
    let keys_meta = crate::key_pool::effective_keys_for_route(route);
    let provider = crate::balance::route_provider(route);

    let quota_expected = crate::balance::resolve_query(route).is_some();
    let mut chosen_id = shared_pool.lock().unwrap().select_key(&SelectParams {
        entry_key: &route.name,
        real_model,
        provider,
        keys_meta: &keys_meta,
        configured_key_ids: &configured_key_ids,
        body: parsed_body,
        now_ms: now_epoch_ms(),
        quota_expected,
    });
    let Some(mut chosen) = chosen_id.take() else {
        return reject_aggregated(
            stream,
            req,
            path,
            429,
            "insufficient_quota",
            "entry_keys_unavailable",
            "入口当前无可用 API Key（额度耗尽或冷却中）",
            Some(model_str),
        );
    };

    let mut switched = false;
    loop {
        // 每次上游尝试（含备用 Key）先捕获当前槽位凭据代次，再读密钥：
        // set_entry_key_secret 先换密钥后递增代次，保证若读取间发生换 Key，此处捕获的代次必为旧代次。
        let attempt_gen = shared_pool
            .lock()
            .unwrap()
            .key_generation(&route.name, &chosen);
        let plain_key: Option<String> = ctx
            .entry_key_secrets
            .lock()
            .unwrap()
            .get(&route.name)
            .and_then(|m| m.get(&chosen))
            .cloned()
            .filter(|k| !k.trim().is_empty());
        let Some(plain_key) = plain_key else {
            return reject_aggregated(
                stream,
                req,
                path,
                401,
                "authentication_error",
                "missing_entry_api_key",
                format!("聚合入口 {} 未配置 API Key", route.name),
                Some(model_str),
            );
        };
        let resp = match run_upstream_once(ctx, route, path, req, url, &plain_key, outgoing) {
            Ok(r) => r,
            Err(detail) => return send_upstream_connect_error(stream, &detail),
        };
        let status = resp.status().as_u16();
        // 尚未向客户端写出任何字节时，仅套餐配额 429 或 DeepSeek 明确余额不足允许评估一次切换。
        if !switched
            && (status == 429 || (provider == crate::balance::Provider::DeepSeek && status >= 400))
        {
            let resp_hdrs = resp_headers(&resp);
            let mut body_bytes = Vec::new();
            let reader = resp.into_body().into_reader();
            let _ = reader
                .take((ERROR_BODY_LIMIT + 1) as u64)
                .read_to_end(&mut body_bytes);
            let is_plan_quota =
                status == 429 && crate::key_pool::is_quota_exhausted_error(status, &body_bytes);
            let is_balance_insufficient =
                crate::key_pool::is_balance_insufficient_error(provider, status, &body_bytes);
            if is_plan_quota || is_balance_insufficient {
                let now_ms = now_epoch_ms();
                // 在同一 KeyPool 锁内完成代次复核与冷却写入/备用选择，杜绝检查与写入间换 Key。
                let (generation_current, backup) = {
                    let mut pool = shared_pool.lock().unwrap();
                    if pool.key_generation(&route.name, &chosen) != attempt_gen {
                        (false, None)
                    } else {
                        if is_balance_insufficient {
                            pool.record_balance_cooldown(&route.name, &chosen, now_ms);
                        } else {
                            let snap = pool.snapshot(&route.name, &chosen).cloned();
                            let kind = crate::key_pool::infer_quota_window_kind(
                                &body_bytes,
                                provider,
                                snap.as_ref(),
                                now_ms,
                            );
                            pool.record_quota_cooldown(&route.name, &chosen, kind, now_ms);
                        }
                        let exclude: HashSet<String> = [chosen.clone()].into_iter().collect();
                        let b = pool.select_backup(
                            &SelectParams {
                                entry_key: &route.name,
                                real_model,
                                provider,
                                keys_meta: &keys_meta,
                                configured_key_ids: &configured_key_ids,
                                body: parsed_body,
                                now_ms,
                                quota_expected,
                            },
                            &exclude,
                        );
                        (true, b)
                    }
                };
                if !generation_current {
                    // 在途旧凭据的配额错误：可回传原结果给本次客户端，但不得写旧冷却、不触发切换或写粘性状态。
                    log::info!(
                        "配额错误返回时凭据已变更，跳过冷却与切换 route={} key_id={}",
                        route.name,
                        chosen
                    );
                    return send_buffered_body(
                        stream, req, ctx, route, status, resp_hdrs, body_bytes,
                    );
                }
                if let Some(backup_id) = backup {
                    log::info!(
                        "配额耗尽切换备用 Key route={} from_key_id={} to_key_id={}",
                        route.name,
                        chosen,
                        backup_id
                    );
                    chosen = backup_id;
                    switched = true;
                    continue;
                }
                // 所有备用 Key 均冷却/不可选：回传原始配额错误与上游恢复信息（如 Retry-After）。
                log::info!(
                    "配额错误无可用备用 Key，保留原始配额错误 route={} key_id={}",
                    route.name,
                    chosen
                );
                record_recent_key_label(
                    ctx,
                    parsed_body,
                    &route.name,
                    &key_label_for(&keys_meta, &chosen),
                );
                return send_buffered_body(stream, req, ctx, route, status, resp_hdrs, body_bytes);
            }
            // 非配额 429 / 非余额不足错误（RPM 限流、400/401/403 等）：绝不切换，原样回传。
            record_recent_key_label(
                ctx,
                parsed_body,
                &route.name,
                &key_label_for(&keys_meta, &chosen),
            );
            return send_buffered_body(stream, req, ctx, route, status, resp_hdrs, body_bytes);
        }
        if switched && status < 400 {
            // 备用成功后才更新粘性映射；同一锁内核验本次备用尝试的凭据代次未变化。
            let mut pool = shared_pool.lock().unwrap();
            if pool.key_generation(&route.name, &chosen) == attempt_gen {
                pool.commit_mapping(
                    &route.name,
                    real_model,
                    parsed_body,
                    &chosen,
                    now_epoch_ms(),
                );
            }
        }
        record_recent_key_label(
            ctx,
            parsed_body,
            &route.name,
            &key_label_for(&keys_meta, &chosen),
        );
        return forward_response_to_client(
            stream,
            req,
            ctx,
            route,
            path,
            resp,
            report,
            outgoing.len(),
            originator,
            started,
        );
    }
}

/// 处理单个请求（在连接线程内调用）。
fn handle_request(stream: &mut TcpStream, req: &Request, ctx: &Ctx) -> io::Result<bool> {
    let started = Instant::now();
    let (path, query) = match req.target.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (req.target.clone(), None),
    };

    if path.trim_end_matches('/') == "/health" {
        let mut payload = ctx.stats.snapshot();
        payload["routes"] = json!(ctx
            .config
            .routes
            .iter()
            .map(|r| r.name.clone())
            .collect::<Vec<_>>());
        payload["entries"] = json!(ctx
            .config
            .routes
            .iter()
            .map(|r| json!({
                "key": r.name,
                "display_name": r.display_name,
                "enabled": r.enabled,
                "preset": r.preset.as_str(),
                "models_count": r.models.len(),
            }))
            .collect::<Vec<_>>());
        payload["listen"] = json!(ctx.config.listen);
        match ctx.log_health.as_ref() {
            Some(health) => {
                let logging = health.snapshot_json();
                if let Some(fields) = logging.as_object() {
                    for (key, value) in fields {
                        payload[key] = value.clone();
                    }
                }
            }
            None => payload["log_writable"] = Value::Null,
        }
        send_json(stream, 200, payload, false)?;
        return Ok(true);
    }

    if req.method.eq_ignore_ascii_case("GET") && path.trim_end_matches('/') == "/v1/models" {
        let payload = crate::codex_integration::build_model_catalog(&ctx.config);
        let models_count = payload["models"].as_array().map_or(0, Vec::len);
        log::info!(
            "聚合模型目录请求 method={} path={} status=200 models_count={models_count}",
            req.method,
            sanitize_log_field(&path, 120)
        );
        send_json(stream, 200, payload, false)?;
        return Ok(true);
    }

    let content_encoding = req
        .header("content-encoding")
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("identity"))
        .map(str::to_string);

    // 纯聚合路由：仅接受可解析 JSON 对象体且 model 为合法 `hcy-<entry_key>/<real_model>`。
    if content_encoding.is_some() {
        return reject_aggregated(
            stream,
            req,
            &path,
            400,
            "invalid_request_error",
            "invalid_aggregated_model",
            "纯聚合路由不支持压缩请求体，无法解析 hcy-<entry_key>/<real_model>",
            None,
        );
    }

    let parsed_body: Value = match serde_json::from_slice::<Value>(&req.body) {
        Ok(parsed) if parsed.is_object() => parsed,
        _ => {
            return reject_aggregated(
                stream,
                req,
                &path,
                400,
                "invalid_request_error",
                "invalid_aggregated_model",
                "请求体必须为 JSON 对象且包含 hcy-<entry_key>/<real_model> 格式的 model 字段",
                None,
            );
        }
    };

    let Some(model_str) = parsed_body.get("model").and_then(Value::as_str) else {
        return reject_aggregated(
            stream,
            req,
            &path,
            400,
            "invalid_request_error",
            "invalid_aggregated_model",
            "缺少 hcy-<entry_key>/<real_model> 格式的 model 字段",
            None,
        );
    };

    let Some(parsed_agg) = parse_aggregated_model(model_str) else {
        return reject_aggregated(
            stream,
            req,
            &path,
            400,
            "invalid_request_error",
            "invalid_aggregated_model",
            "仅支持 hcy-<entry_key>/<real_model> 格式的聚合模型 ID",
            Some(model_str),
        );
    };

    let (entry_key, real_model) = match parsed_agg {
        Ok(pair) => pair,
        Err(msg) => {
            return reject_aggregated(
                stream,
                req,
                &path,
                400,
                "invalid_request_error",
                "invalid_aggregated_model",
                msg,
                Some(model_str),
            );
        }
    };

    let route: &Route = match ctx.config.resolve_aggregated(entry_key, real_model) {
        Ok(r) => r,
        Err(err) => {
            return reject_aggregated(
                stream,
                req,
                &path,
                err.status_code(),
                "invalid_request_error",
                err.code(),
                err.to_string(),
                Some(model_str),
            );
        }
    };

    let rest = match &query {
        Some(q) => format!("{path}?{q}"),
        None => path.clone(),
    };

    let originator = req.header("originator").unwrap_or("").to_string();
    ctx.stats.record_client(&originator);

    // 统一由入口 `preset` + `compat` 覆盖项驱动，不再按路由名硬编码。
    let mut options = RewriteOptions::from(&route.compat);
    options.raw_body_bytes = Some(req.body.len());
    let (mut rewritten, report) = rewrite_request_body_with_options(&parsed_body, &options);
    rewritten["model"] = Value::String(real_model.to_string());
    let outgoing: Vec<u8> = serde_json::to_string(&rewritten)
        .unwrap_or_else(|_| String::from_utf8_lossy(&req.body).into_owned())
        .into_bytes();
    ctx.stats.record_for_entry(Some(&route.name), &report);

    let url = join_upstream_url(&route.upstream, &rest);

    // 旧无 keys 配置走原单密钥路径（行为完全不变）；配置 keys 的入口走共享快照池路径。
    if !route.keys_explicit {
        let Some(key) = ctx
            .entry_secrets
            .lock()
            .unwrap()
            .get(&route.name)
            .cloned()
            .filter(|k| !k.trim().is_empty())
        else {
            return reject_aggregated(
                stream,
                req,
                &path,
                401,
                "authentication_error",
                "missing_entry_api_key",
                format!("聚合入口 {} 未配置 API Key", route.name),
                Some(model_str),
            );
        };
        let resp = match run_upstream_once(ctx, route, &path, req, &url, &key, &outgoing) {
            Ok(r) => r,
            Err(detail) => return send_upstream_connect_error(stream, &detail),
        };
        let default_label =
            key_label_for(&crate::key_pool::effective_keys_for_route(route), "default");
        record_recent_key_label(ctx, &parsed_body, &route.name, &default_label);
        return forward_response_to_client(
            stream,
            req,
            ctx,
            route,
            &path,
            resp,
            &report,
            outgoing.len(),
            &originator,
            started,
        );
    }

    forward_pool_request(
        stream,
        req,
        ctx,
        route,
        model_str,
        real_model,
        &parsed_body,
        &path,
        &url,
        &outgoing,
        &report,
        &originator,
        started,
    )
}

/// 复制响应头为 (name, value) 列表（需要在消费 body 前完成）。
fn resp_headers(resp: &ureq::http::Response<ureq::Body>) -> Vec<(String, String)> {
    resp.headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|s| (k.as_str().to_string(), s.to_string()))
        })
        .collect()
}

/// 单连接服务循环：解析 → 处理 → 视保活决定是否继续。
fn serve_connection(mut stream: TcpStream, ctx: Arc<Ctx>) {
    // 连接线程使用阻塞读取。显式设定 accepted socket 的模式，避免平台差异。
    if let Err(error) = stream.set_nonblocking(false) {
        log::debug!("无法设置客户端连接模式：{error}");
        return;
    }
    let _ = stream.set_nodelay(true);
    let peer = stream.peer_addr().ok();
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    loop {
        match read_request(&mut reader) {
            Ok(Some(req)) => {
                let conn_close = req
                    .header("connection")
                    .is_some_and(|v| v.eq_ignore_ascii_case("close"));
                let keep_alive = !req.version10 && !conn_close;
                match handle_request(&mut stream, &req, &ctx) {
                    Ok(true) if keep_alive => continue,
                    _ => break,
                }
            }
            Ok(None) => break,
            Err(ReadError::PayloadTooLarge(limit)) => {
                let _ = send_json(
                    &mut stream,
                    413,
                    json!({
                        "error": {
                            "type": "invalid_request_error",
                            "code": "payload_too_large",
                            "message": format!("请求体超过安全上限（{} MB）", limit / 1024 / 1024),
                        }
                    }),
                    true,
                );
                break;
            }
            Err(ReadError::Io(e)) => {
                log::debug!("客户端 {peer:?} 连接异常：{e}");
                break;
            }
        }
    }
}

/// 运行中的代理服务句柄。
pub struct ServerHandle {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    stats: Arc<Stats>,
    entry_secrets: EntrySecrets,
    entry_key_secrets: EntryKeySecrets,
    key_pool: Arc<Mutex<crate::key_pool::SharedKeyPool>>,
    recent_key_usage: RecentKeyUsageSlot,
    /// 本 handle 是否已完成首次 `configure_pool` 绑定：区分新实例绑定已有共享池与同实例真重配置。
    pool_bound: std::sync::atomic::AtomicBool,
}

impl ServerHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stats(&self) -> Arc<Stats> {
        self.stats.clone()
    }

    /// 热更新某入口的托管 API Key（`None` 表示清除）。
    pub fn set_entry_secret(&self, entry_key: &str, plaintext: Option<String>) {
        self.set_entry_key_secret(entry_key, "default", plaintext);
    }

    /// 热更新 `(entryKey, keyId)` 的托管 API Key；`default` 同步更新旧单密钥表。
    pub fn set_entry_key_secret(&self, entry_key: &str, key_id: &str, plaintext: Option<String>) {
        let clean: Option<String> = plaintext.and_then(|k| {
            let t = k.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        });
        if key_id == "default" {
            let mut guard = self.entry_secrets.lock().unwrap();
            match &clean {
                Some(k) => {
                    guard.insert(entry_key.to_string(), k.clone());
                }
                None => {
                    guard.remove(entry_key);
                }
            }
        }
        let changed = {
            let mut pool_guard = self.entry_key_secrets.lock().unwrap();
            let entry_map = pool_guard.entry(entry_key.to_string()).or_default();
            let prev = entry_map.get(key_id).cloned();
            match &clean {
                Some(k) => {
                    entry_map.insert(key_id.to_string(), k.clone());
                }
                None => {
                    entry_map.remove(key_id);
                }
            }
            prev != clean
        };
        // 同一凭据重复设置保留快照/冷却；凭据实际变化（含清除）按槽位代次失效。
        if changed {
            let pool = self.key_pool.lock().unwrap().clone();
            pool.lock()
                .unwrap()
                .invalidate_credential(entry_key, key_id);
        }
    }

    /// 绑定与 Tauri 共享的额度快照池，并批量注入池化明文密钥（启动时先注入再放行流量）。
    pub fn configure_pool(
        &self,
        pool: crate::key_pool::SharedKeyPool,
        secrets: HashMap<(String, String), String>,
    ) {
        *self.key_pool.lock().unwrap() = pool.clone();
        let first_bind = !self
            .pool_bound
            .swap(true, std::sync::atomic::Ordering::SeqCst);
        if first_bind {
            // 新 handle 首次绑定已有共享池（含重启原样配置）：代次/快照/冷却存于共享池，跨重启保持，绝不清空。
            let mut legacy = self.entry_secrets.lock().unwrap();
            let mut map = self.entry_key_secrets.lock().unwrap();
            map.clear();
            for ((entry, kid), plain) in secrets {
                if kid == "default" {
                    legacy.insert(entry.clone(), plain.clone());
                }
                map.entry(entry).or_default().insert(kid, plain);
            }
            return;
        }
        // 同 handle 真重配置：只失效值实际变化/新增/移除的槽位，未变化槽位保持不动。
        let changed_slots: Vec<(String, String)> = {
            let mut legacy = self.entry_secrets.lock().unwrap();
            let mut map = self.entry_key_secrets.lock().unwrap();
            let old_map = map.clone();
            map.clear();
            for ((entry, kid), plain) in &secrets {
                if kid == "default" {
                    legacy.insert(entry.clone(), plain.clone());
                }
                map.entry(entry.clone())
                    .or_default()
                    .insert(kid.clone(), plain.clone());
            }
            let mut slots: Vec<(String, String)> = Vec::new();
            for (entry, m) in &old_map {
                for (kid, old_plain) in m {
                    let new_plain = map.get(entry).and_then(|mm| mm.get(kid));
                    if new_plain != Some(old_plain) {
                        slots.push((entry.clone(), kid.clone()));
                    }
                }
            }
            for (entry, m) in map.iter() {
                for (kid, new_plain) in m {
                    let old_plain = old_map.get(entry).and_then(|mm| mm.get(kid));
                    if old_plain != Some(new_plain)
                        && !slots.iter().any(|(e, k)| e == entry && k == kid)
                    {
                        slots.push((entry.clone(), kid.clone()));
                    }
                }
            }
            slots
        };
        if !changed_slots.is_empty() {
            let mut pool_state = pool.lock().unwrap();
            for (entry, kid) in changed_slots {
                pool_state.invalidate_credential(&entry, &kid);
            }
        }
    }

    /// 绑定与 Tauri 共享的任务最近使用 Key 备注名存储（未绑定时记录为空操作，便于纯 core 测试隔离）。
    pub fn configure_recent_key_usage(
        &self,
        store: Arc<crate::recent_key_usage::RecentKeyUsageStore>,
    ) {
        *self.recent_key_usage.lock().unwrap() = Some(store);
    }

    /// 停止接受新连接并等待 accept 线程退出（在途请求由各自连接线程收尾）。
    pub fn shutdown(mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
    }
}

/// 启动代理服务（非阻塞，accept 在后台线程）。
pub fn start(config: ResolvedConfig) -> io::Result<ServerHandle> {
    start_with_secrets(config, None, HashMap::new())
}

/// 启动代理服务，并把文件日志健康状态并入 `/health`。
pub fn start_with_log_health(
    config: ResolvedConfig,
    log_health: Option<Arc<LogHealth>>,
) -> io::Result<ServerHandle> {
    start_with_secrets(config, log_health, HashMap::new())
}

struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_conn(counter: &Arc<AtomicUsize>, limit: usize) -> Option<ConnGuard> {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        if cur >= limit {
            return None;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(ConnGuard(counter.clone())),
            Err(next) => cur = next,
        }
    }
}

/// 启动代理服务，并注入日志健康状态与受控入口密钥表（内存态）。
pub fn start_with_secrets(
    config: ResolvedConfig,
    log_health: Option<Arc<LogHealth>>,
    initial_secrets: HashMap<String, String>,
) -> io::Result<ServerHandle> {
    let listener = TcpListener::bind(&config.listen)?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let stats = Arc::new(Stats::new());
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(None)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_recv_body(Some(READ_TIMEOUT))
        .http_status_as_error(false)
        .user_agent(ureq::config::AutoHeaderValue::None)
        .accept(ureq::config::AutoHeaderValue::None)
        .accept_encoding(ureq::config::AutoHeaderValue::None)
        .build()
        .into();
    let mut initial_pool: HashMap<String, HashMap<String, String>> = HashMap::new();
    for (k, v) in &initial_secrets {
        initial_pool
            .entry(k.clone())
            .or_default()
            .insert("default".to_string(), v.clone());
    }
    let entry_secrets: EntrySecrets = Arc::new(Mutex::new(initial_secrets));
    let entry_key_secrets: EntryKeySecrets = Arc::new(Mutex::new(initial_pool));
    let key_pool = Arc::new(Mutex::new(crate::key_pool::KeyPoolState::shared()));
    let recent_key_usage: RecentKeyUsageSlot = Arc::new(Mutex::new(None));
    let ctx = Arc::new(Ctx {
        config,
        stats: stats.clone(),
        agent,
        entry_secrets: entry_secrets.clone(),
        entry_key_secrets: entry_key_secrets.clone(),
        key_pool: key_pool.clone(),
        log_health,
        recent_key_usage: recent_key_usage.clone(),
    });
    let active_conns = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown2 = shutdown.clone();
    let accept_thread = std::thread::spawn(move || loop {
        if shutdown2.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let Some(guard) = try_acquire_conn(&active_conns, MAX_CONCURRENT_CONNS) else {
                    let _ = send_json(
                        &mut stream,
                        503,
                        json!({
                            "error": {
                                "type": "server_error",
                                "code": "too_many_connections",
                                "message": "并发连接数已达上限，请稍后重试",
                            }
                        }),
                        true,
                    );
                    continue;
                };
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let _guard = guard;
                    serve_connection(stream, ctx);
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                log::warn!("accept 失败：{e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    });
    Ok(ServerHandle {
        addr,
        shutdown,
        accept_thread: Some(accept_thread),
        stats,
        entry_secrets,
        entry_key_secrets,
        key_pool,
        recent_key_usage,
        pool_bound: std::sync::atomic::AtomicBool::new(false),
    })
}

#[cfg(test)]
mod tests {
    use super::join_upstream_url;

    #[test]
    fn join_upstream_url_handles_deepseek_kimi_glm_paths() {
        assert_eq!(
            join_upstream_url("https://api.deepseek.com", "/v1/responses"),
            "https://api.deepseek.com/v1/responses"
        );
        assert_eq!(
            join_upstream_url("https://api.kimi.com/coding/v1", "/v1/responses"),
            "https://api.kimi.com/coding/v1/responses"
        );
        assert_eq!(
            join_upstream_url("https://open.bigmodel.cn/api/v1", "/v1/responses"),
            "https://open.bigmodel.cn/api/v1/responses"
        );
        assert_eq!(
            join_upstream_url("https://api.deepseek.com/v1/", "/v1/responses?foo=1"),
            "https://api.deepseek.com/v1/responses?foo=1"
        );
    }

    #[test]
    fn read_chunked_limited_rejects_oversized_body() {
        let raw = b"a\r\n0123456789\r\n0\r\n\r\n";
        let mut reader = std::io::BufReader::new(&raw[..]);
        assert!(matches!(
            super::read_chunked_limited(&mut reader, 5),
            Err(super::ReadError::PayloadTooLarge(5))
        ));
    }

    #[test]
    fn redact_secret_like_tokens_masks_bearer_and_sk() {
        let cleaned =
            super::redact_secret_like_tokens("invalid Bearer secretTok123 and sk-abcdefgh123456");
        assert!(!cleaned.contains("secretTok123"));
        assert!(!cleaned.contains("abcdefgh123456"));
        assert!(cleaned.contains("Bearer ***"));
        assert!(cleaned.contains("sk-***"));
    }

    #[test]
    fn try_acquire_conn_enforces_limit_and_releases_on_drop() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;
        let counter = Arc::new(AtomicUsize::new(0));
        let g1 = super::try_acquire_conn(&counter, 2).unwrap();
        let g2 = super::try_acquire_conn(&counter, 2).unwrap();
        assert!(super::try_acquire_conn(&counter, 2).is_none());
        drop(g1);
        assert!(super::try_acquire_conn(&counter, 2).is_some());
        drop(g2);
    }
}
