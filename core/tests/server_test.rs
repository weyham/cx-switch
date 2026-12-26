//! server.rs 集成测试：本地 echo 上游 + 真 TCP 客户端，验证逐字透传 / 改写 / SSE 流式 / 4xx 回传。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use halcyon_core::config::{
    CompatOverrides, Config, EntryModel, Preset, ResolvedConfig, UpstreamEntry,
};
use halcyon_core::logging::LogHealth;
use halcyon_core::server;

/// 真 TCP 集成测试串行执行：并行跑多个 proxy+upstream 实例会在 macOS CI 上
/// 偶发新连接被内核立即关闭（端口快速回收 + TIME_WAIT 元组冲突），表现为
/// 客户端首读 EOF/RST（两次 CI 实证）。串行消除资源竞争变量，不影响被测逻辑。
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct CaptureLogger {
    lines: std::sync::Mutex<Vec<(log::Level, String)>>,
}

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            self.lines
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((record.level(), record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

fn captured_logs() -> &'static std::sync::Mutex<Vec<(log::Level, String)>> {
    static LOGGER: std::sync::OnceLock<CaptureLogger> = std::sync::OnceLock::new();
    let logger = LOGGER.get_or_init(|| CaptureLogger {
        lines: std::sync::Mutex::new(Vec::new()),
    });
    let _ = log::set_logger(logger);
    log::set_max_level(log::LevelFilter::Info);
    &logger.lines
}

#[derive(Debug, Clone)]
struct Captured {
    path: String,
    authorization: Option<String>,
    leaked_headers: Vec<String>,
    body: Vec<u8>,
}

/// 启动一个 echo 上游：/sse 发 3 块延迟 chunk，/err 回 401，其余把请求体原样回显。
/// 收到的每个请求通过 channel 上报。
fn start_echo_upstream() -> (SocketAddr, Receiver<Captured>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = channel::<Captured>();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let tx = tx.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.is_empty() {
                    return;
                }
                let mut parts = line.split_whitespace();
                let _method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let mut length = 0usize;
                let mut authorization = None;
                let mut leaked_headers = Vec::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).is_err() || h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        let lk = k.trim().to_ascii_lowercase();
                        if lk == "content-length" {
                            length = v.trim().parse().unwrap_or(0);
                        } else if lk == "authorization" {
                            authorization = Some(v.trim().to_string());
                        } else if matches!(
                            lk.as_str(),
                            "chatgpt-account-id" | "x-api-key" | "api-key"
                        ) {
                            leaked_headers.push(lk);
                        }
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                if path.contains("/sse") {
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n")
                        .unwrap();
                    for chunk in ["data: one\n\n", "data: two\n\n", "data: three\n\n"] {
                        let frame = format!("{:x}\r\n{}\r\n", chunk.len(), chunk);
                        stream.write_all(frame.as_bytes()).unwrap();
                        stream.flush().unwrap();
                        thread::sleep(Duration::from_millis(150));
                    }
                    stream.write_all(b"0\r\n\r\n").unwrap();
                    stream.flush().unwrap();
                } else if path.contains("/err") {
                    let err = br#"{"error":{"message":"invalid api key"}}"#;
                    let head = format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                        err.len()
                    );
                    stream.write_all(head.as_bytes()).unwrap();
                    stream.write_all(err).unwrap();
                } else {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    stream.write_all(head.as_bytes()).unwrap();
                    stream.write_all(&body).unwrap();
                }
                let _ = tx.send(Captured {
                    path: path.clone(),
                    authorization,
                    leaked_headers,
                    body,
                });
                let _ = stream.flush();
                // macOS/BSD：close 时接收缓冲区若有未读数据会发 RST，丢弃在途响应。
                // 优雅关闭：先 shutdown(Write) 发 FIN，再排空对端残余数据，最后才 drop。
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let _ = reader
                    .get_mut()
                    .set_read_timeout(Some(Duration::from_millis(300)));
                let mut sink = Vec::new();
                let _ = reader.read_to_end(&mut sink);
            });
        }
    });
    (addr, rx)
}

fn shim_config(
    upstream: SocketAddr,
    extra_route: bool,
) -> (ResolvedConfig, std::collections::HashMap<String, String>) {
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(
        "e".to_string(),
        UpstreamEntry {
            display_name: "Entry E".to_string(),
            enabled: true,
            preset: Some(Preset::Generic),
            upstream: format!("http://{upstream}/base/v1"),
            models: vec![EntryModel {
                id: "m".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    if extra_route {
        entries.insert(
            "other".to_string(),
            UpstreamEntry {
                display_name: "Other".to_string(),
                enabled: true,
                preset: Some(Preset::Generic),
                upstream: "http://127.0.0.1:9/none".to_string(),
                models: vec![EntryModel {
                    id: "m".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
    }
    let cfg = ResolvedConfig::try_from(Config {
        listen: "127.0.0.1:0".to_string(),
        entries,
        ..Default::default()
    })
    .unwrap();
    let mut secrets = std::collections::HashMap::new();
    secrets.insert("e".to_string(), "sk-synthetic-e-0000".to_string());
    (cfg, secrets)
}

fn start_default(upstream: SocketAddr, extra_route: bool) -> server::ServerHandle {
    let (cfg, secrets) = shim_config(upstream, extra_route);
    server::start_with_secrets(cfg, None, secrets).unwrap()
}

/// 发一个原始 HTTP 请求，返回 (status, 响应头文本, body)。
fn raw_request(addr: SocketAddr, req: &[u8]) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(req).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .unwrap_or_else(|e| panic!("读取状态行失败 addr={addr}: {e}"));
    assert!(
        !status_line.is_empty(),
        "代理未返回状态行（连接被提前关闭）addr={addr}"
    );
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut heads = String::new();
    let mut length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).unwrap();
        if h == "\r\n" || h.is_empty() {
            break;
        }
        heads.push_str(&h);
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                length = v.trim().parse().ok();
            }
            if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.trim().eq_ignore_ascii_case("chunked")
            {
                chunked = true;
            }
        }
    }
    let mut body = Vec::new();
    if let Some(l) = length {
        body.resize(l, 0);
        reader.read_exact(&mut body).unwrap();
    } else if chunked {
        loop {
            let mut sz = String::new();
            reader.read_line(&mut sz).unwrap();
            let n = usize::from_str_radix(sz.trim(), 16).unwrap();
            if n == 0 {
                let mut end = String::new();
                let _ = reader.read_line(&mut end);
                break;
            }
            let mut c = vec![0u8; n];
            reader.read_exact(&mut c).unwrap();
            body.extend_from_slice(&c);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    }
    (status, heads, body)
}

#[test]
fn aggregated_rewrites_model_and_preserves_messages_when_no_fixes_needed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, rx) = start_echo_upstream();
    let shim = start_default(up, false);
    let body = br#"{"model":"hcy-e/m","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}]}"#;
    let req = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut full = req.into_bytes();
    full.extend_from_slice(body);
    let (status, _h, resp_body) = raw_request(shim.addr(), &full);
    assert_eq!(status, 200);
    let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        got.path, "/base/v1/responses",
        "去重 /v1 后接到 upstream base 路径上"
    );
    assert_eq!(
        got.authorization.as_deref(),
        Some("Bearer sk-synthetic-e-0000")
    );
    let sent: serde_json::Value = serde_json::from_slice(&got.body).unwrap();
    let echoed: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
    assert_eq!(sent["model"], "m");
    assert_eq!(sent["input"][0]["content"][0]["text"], "hi");
    assert_eq!(echoed, sent);
    shim.shutdown();
}

#[test]
fn orphan_output_is_rewritten_before_forwarding() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, rx) = start_echo_upstream();
    let shim = start_default(up, false);
    let body = br#"{"model":"hcy-e/m","input":[{"type":"function_call_output","name":"send_message_to_thread","namespace":"codex_app","output":"hello"}]}"#;
    let req = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut full = req.into_bytes();
    full.extend_from_slice(body);
    let (status, _h, _b) = raw_request(shim.addr(), &full);
    assert_eq!(status, 200);
    let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let text = String::from_utf8(got.body).unwrap();
    assert!(
        text.contains(r#""type":"message""#),
        "孤儿条目应被改写成 user 消息：{text}"
    );
    assert!(text.contains("跨任务消息"), "应带来源标注头：{text}");
    assert!(
        !text.contains("function_call_output"),
        "原条目不应再出现：{text}"
    );
    shim.shutdown();
}

#[test]
fn interleaved_tool_round_is_reordered_before_forwarding() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, rx) = start_echo_upstream();
    let shim = start_default(up, false);
    let body = br#"{"model":"hcy-e/m","input":[{"type":"function_call","call_id":"sg_call_1","name":"exec_command","arguments":"{}"},{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"thinking"}]},{"type":"function_call_output","call_id":"sg_call_1","output":"ok"}]}"#;
    let req = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut full = req.into_bytes();
    full.extend_from_slice(body);
    let (status, _h, _b) = raw_request(shim.addr(), &full);
    assert_eq!(status, 200);

    let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let forwarded: serde_json::Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(forwarded["input"][0]["type"], "function_call");
    assert_eq!(forwarded["input"][1]["type"], "function_call_output");
    assert_eq!(forwarded["input"][2]["type"], "reasoning");
    shim.shutdown();
}

#[test]
fn empty_text_message_is_dropped_before_forwarding() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, rx) = start_echo_upstream();
    let shim = start_default(up, false);
    let body = br#"{"model":"hcy-e/m","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":""}]}]}"#;
    let req = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut full = req.into_bytes();
    full.extend_from_slice(body);
    let (status, _h, _b) = raw_request(shim.addr(), &full);
    assert_eq!(status, 200);

    let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let forwarded: serde_json::Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(forwarded["input"].as_array().unwrap().len(), 1);
    assert_eq!(forwarded["input"][0]["role"], "user");
    shim.shutdown();
}

#[test]
fn sse_streams_chunk_by_chunk() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, _rx) = start_echo_upstream();
    let shim = start_default(up, false);
    let mut stream = TcpStream::connect(shim.addr()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let body = br#"{"model":"hcy-e/m","input":[]}"#;
    let req = format!(
        "POST /v1/sse HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("200"), "{line}");
    let mut header_text = String::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).unwrap();
        if h == "\r\n" || h.is_empty() {
            break;
        }
        header_text.push_str(&h);
    }
    assert!(
        header_text
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked"),
        "{header_text}"
    );

    // 逐块到达：第 1 块与最后一块之间应有明显时间差（上游每块延迟 150ms）
    let start = Instant::now();
    let mut arrivals = Vec::new();
    let mut content = String::new();
    loop {
        let mut sz = String::new();
        reader.read_line(&mut sz).unwrap();
        let n = usize::from_str_radix(sz.trim(), 16).unwrap();
        if n == 0 {
            break;
        }
        let mut c = vec![0u8; n];
        reader.read_exact(&mut c).unwrap();
        arrivals.push(start.elapsed());
        content.push_str(&String::from_utf8(c).unwrap());
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    assert_eq!(arrivals.len(), 3, "应收到 3 块：{content}");
    assert_eq!(content, "data: one\n\ndata: two\n\ndata: three\n\n");
    let gap = arrivals[2] - arrivals[0];
    assert!(
        gap >= Duration::from_millis(200),
        "块间应有延迟（真流式），实际 {gap:?}"
    );
    shim.shutdown();
}

#[test]
fn upstream_4xx_is_returned_with_body_intact() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, _rx) = start_echo_upstream();
    let shim = start_default(up, false);
    let body = br#"{"model":"hcy-e/m","input":[]}"#;
    let (status, resp_body) = post_json_with_auth(shim.addr(), "/v1/err", None, body);
    assert_eq!(status, 401);
    assert_eq!(resp_body, br#"{"error":{"message":"invalid api key"}}"#);
    shim.shutdown();
}

#[test]
fn health_and_non_aggregated_request_fail_closed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, rx) = start_echo_upstream();
    let shim = start_default(up, true);

    let (status, _h, body) = raw_request(
        shim.addr(),
        b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 200);
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains(r#""version""#), "{text}");
    assert!(text.contains(r#""e""#), "entries/routes 里应有 e：{text}");
    assert!(!text.contains("route_last_request_ms"), "不应再输出旧字段");

    let (status, _h, body) = raw_request(
        shim.addr(),
        b"GET /nope/x HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 400);
    assert!(String::from_utf8(body)
        .unwrap()
        .contains("invalid_aggregated_model"));

    // 旧前缀无 hcy- 模型 → 400 fail closed
    let (status, body) = post_json_with_auth(
        shim.addr(),
        "/e/v1/responses",
        Some("Bearer legacy-token"),
        br#"{"model":"m","input":[]}"#,
    );
    assert_eq!(status, 400);
    assert!(String::from_utf8(body)
        .unwrap()
        .contains("invalid_aggregated_model"));
    assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
    shim.shutdown();
}

#[test]
fn health_exposes_file_log_health() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, _rx) = start_echo_upstream();
    let log_health = Arc::new(LogHealth::new());
    let (cfg, secrets) = shim_config(up, true);
    let shim = server::start_with_secrets(cfg, Some(log_health), secrets).unwrap();

    let (status, _headers, body) = raw_request(
        shim.addr(),
        b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 200);
    let health: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(health["log_writable"], serde_json::json!(false));
    assert_eq!(health["log_mode"], serde_json::json!("primary"));
    assert_eq!(health["log_write_failures"], serde_json::json!(0));
    shim.shutdown();
}

#[test]
fn route_activity_is_recorded_in_entry_stats() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, _rx) = start_echo_upstream();
    let shim = start_default(up, true);

    let (status, _b) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        None,
        br#"{"model":"hcy-e/m","input":[]}"#,
    );
    assert_eq!(status, 200);

    let (status, _h, health) = raw_request(
        shim.addr(),
        b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 200);
    let json: serde_json::Value = serde_json::from_slice(&health).unwrap();
    let entry_stats = json["entry_stats"].as_object().unwrap();
    assert!(
        entry_stats["e"]["last_request_ms"].as_u64().unwrap_or(0) > 0,
        "有流量的入口应记录时间：{json}"
    );
    assert!(
        entry_stats.get("other").is_none(),
        "无流量的入口不应出现：{json}"
    );
    shim.shutdown();
}

fn post_json_with_auth(
    addr: SocketAddr,
    path: &str,
    auth: Option<&str>,
    body: &[u8],
) -> (u16, Vec<u8>) {
    let auth_line = auth
        .map(|a| format!("Authorization: {a}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n{auth_line}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut full = req.into_bytes();
    full.extend_from_slice(body);
    let (status, _h, resp_body) = raw_request(addr, &full);
    (status, resp_body)
}

#[test]
fn aggregated_models_split_same_model_with_distinct_keys_and_no_leak() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up1, rx1) = start_echo_upstream();
    let (up2, rx2) = start_echo_upstream();
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(
        "kimi1".to_string(),
        UpstreamEntry {
            display_name: "Kimi 1".to_string(),
            enabled: true,
            preset: Some(Preset::Kimi),
            upstream: format!("http://{up1}/v1"),
            models: vec![EntryModel {
                id: "kimi-k3".to_string(),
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
            upstream: format!("http://{up2}/v1"),
            models: vec![EntryModel {
                id: "kimi-k3".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let cfg = ResolvedConfig::try_from(Config {
        listen: "127.0.0.1:0".to_string(),
        entries,
        ..Default::default()
    })
    .unwrap();

    let key1 = "sk-synthetic-kimi-one-1111";
    let key2 = "sk-synthetic-kimi-two-2222";
    let mut secrets = std::collections::HashMap::new();
    secrets.insert("kimi1".to_string(), key1.to_string());
    secrets.insert("kimi2".to_string(), key2.to_string());
    let shim = server::start_with_secrets(cfg, None, secrets).unwrap();

    // 发 hcy-kimi1/kimi-k3（入站故意带官方模拟 token）
    let body1 = br#"{"model":"hcy-kimi1/kimi-k3","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}]}"#;
    let (st1, _) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        Some("Bearer official-chatgpt-token"),
        body1,
    );
    assert_eq!(st1, 200);
    let got1 = rx1.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(got1.path, "/v1/responses", "应去重 /v1/v1");
    assert_eq!(
        got1.authorization.as_deref(),
        Some("Bearer sk-synthetic-kimi-one-1111")
    );
    let parsed1: serde_json::Value = serde_json::from_slice(&got1.body).unwrap();
    assert_eq!(parsed1["model"], "kimi-k3");

    // 发 hcy-kimi2/kimi-k3（入站故意带 PROXY_MANAGED）
    let body2 = br#"{"model":"hcy-kimi2/kimi-k3","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi2"}]}]}"#;
    let (st2, _) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        Some("Bearer PROXY_MANAGED"),
        body2,
    );
    assert_eq!(st2, 200);
    let got2 = rx2.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(got2.path, "/v1/responses");
    assert_eq!(
        got2.authorization.as_deref(),
        Some("Bearer sk-synthetic-kimi-two-2222")
    );
    let parsed2: serde_json::Value = serde_json::from_slice(&got2.body).unwrap();
    assert_eq!(parsed2["model"], "kimi-k3");

    // /health 绝不包含任何密钥明文
    let (hs, _, hbody) = raw_request(
        shim.addr(),
        b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(hs, 200);
    let htext = String::from_utf8(hbody).unwrap();
    assert!(!htext.contains(key1));
    assert!(!htext.contains(key2));
    assert!(!htext.contains("official-chatgpt-token"));
    shim.shutdown();
}

#[test]
fn aggregated_failures_fail_closed_with_zero_upstream_calls() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, rx) = start_echo_upstream();
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(
        "active".to_string(),
        UpstreamEntry {
            enabled: true,
            preset: Some(Preset::Generic),
            upstream: format!("http://{up}/v1"),
            models: vec![EntryModel {
                id: "m1".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    entries.insert(
        "nokey".to_string(),
        UpstreamEntry {
            enabled: true,
            preset: Some(Preset::Generic),
            upstream: format!("http://{up}/v1"),
            models: vec![EntryModel {
                id: "m1".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    entries.insert(
        "disabled".to_string(),
        UpstreamEntry {
            enabled: false,
            preset: Some(Preset::Generic),
            upstream: format!("http://{up}/v1"),
            models: vec![EntryModel {
                id: "m1".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let cfg = ResolvedConfig::try_from(Config {
        listen: "127.0.0.1:0".to_string(),
        entries,
        ..Default::default()
    })
    .unwrap();
    let mut secrets = std::collections::HashMap::new();
    secrets.insert("active".to_string(), "sk-synthetic-active-1111".to_string());
    let shim = server::start_with_secrets(cfg, None, secrets).unwrap();

    // 畸形 hcy- → 400
    let (st, _) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        Some("Bearer PROXY_MANAGED"),
        br#"{"model":"hcy-no-slash","input":[]}"#,
    );
    assert_eq!(st, 400);
    // 非聚合模型（不含 hcy- 前缀）→ 400
    let (st, _) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        Some("Bearer PROXY_MANAGED"),
        br#"{"model":"m1","input":[]}"#,
    );
    assert_eq!(st, 400);
    // 未知入口 → 404
    let (st, _) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        Some("Bearer PROXY_MANAGED"),
        br#"{"model":"hcy-ghost/m1","input":[]}"#,
    );
    assert_eq!(st, 404);
    // 已停用入口 → 404
    let (st, _) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        Some("Bearer PROXY_MANAGED"),
        br#"{"model":"hcy-disabled/m1","input":[]}"#,
    );
    assert_eq!(st, 404);
    // 未登记模型 → 404
    let (st, _) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        Some("Bearer PROXY_MANAGED"),
        br#"{"model":"hcy-active/unlisted","input":[]}"#,
    );
    assert_eq!(st, 404);
    // 缺托管 Key → 401（不得透传 PROXY_MANAGED 或其他 token）
    let (st, _) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        Some("Bearer official-token"),
        br#"{"model":"hcy-nokey/m1","input":[]}"#,
    );
    assert_eq!(st, 401);
    // 旧前缀且非聚合模型 → 400 fail closed
    let (st, _) = post_json_with_auth(
        shim.addr(),
        "/nokey/responses",
        Some("Bearer PROXY_MANAGED"),
        br#"{"model":"m1","input":[]}"#,
    );
    assert_eq!(st, 400);

    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "fail closed 时绝不应发起上游请求"
    );
    shim.shutdown();
}

#[test]
fn arbitrary_entry_name_with_kimi_preset_triggers_kimi_compat() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, rx) = start_echo_upstream();
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(
        "custom-relay-x".to_string(),
        UpstreamEntry {
            display_name: "Relay X".to_string(),
            enabled: true,
            preset: Some(Preset::Kimi),
            upstream: format!("http://{up}/v1"),
            models: vec![EntryModel {
                id: "m-x".to_string(),
                ..Default::default()
            }],
            compat: CompatOverrides::default(),
            ..Default::default()
        },
    );
    let cfg = ResolvedConfig::try_from(Config {
        listen: "127.0.0.1:0".to_string(),
        entries,
        ..Default::default()
    })
    .unwrap();
    let mut secrets = std::collections::HashMap::new();
    secrets.insert(
        "custom-relay-x".to_string(),
        "sk-synthetic-relay-3333".to_string(),
    );
    let shim = server::start_with_secrets(cfg, None, secrets).unwrap();

    let body = serde_json::json!({
        "model": "hcy-custom-relay-x/m-x",
        "input": [
            {"type": "function_call", "call_id": "c1", "name": "view_image", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_image", "image_url": "data:image/png;base64,AAA"}]},
            {"type": "function_call", "call_id": "c2", "name": "view_image", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c2", "output": [{"type": "input_image", "image_url": "data:image/png;base64,BBB"}]}
        ]
    });
    let raw = serde_json::to_vec(&body).unwrap();
    let (st, _) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        Some("Bearer PROXY_MANAGED"),
        &raw,
    );
    assert_eq!(st, 200);
    let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let forwarded: serde_json::Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(forwarded["model"], "m-x");
    assert_eq!(forwarded["input"][1]["output"][0]["type"], "input_text");
    assert_eq!(forwarded["input"][3]["output"][0]["type"], "input_text");
    shim.shutdown();
}

#[test]
fn v1_models_and_aggregated_header_stripping() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let logs = captured_logs();
    logs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let (up, rx) = start_echo_upstream();
    let mut entries = std::collections::BTreeMap::new();
    entries.insert(
        "kimi1".to_string(),
        UpstreamEntry {
            display_name: "Kimi 1".to_string(),
            enabled: true,
            preset: Some(Preset::Kimi),
            upstream: format!("http://{up}/v1"),
            models: vec![EntryModel {
                id: "kimi-k3".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    entries.insert(
        "ds1".to_string(),
        UpstreamEntry {
            display_name: "DeepSeek 1".to_string(),
            enabled: true,
            preset: Some(Preset::DeepSeek),
            upstream: format!("http://{up}/v1"),
            models: vec![EntryModel {
                id: "deepseek-flash".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    entries.insert(
        "off".to_string(),
        UpstreamEntry {
            display_name: "Off".to_string(),
            enabled: false,
            preset: Some(Preset::DeepSeek),
            upstream: format!("http://{up}/v1"),
            models: vec![EntryModel {
                id: "deepseek-flash".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let cfg = ResolvedConfig::try_from(Config {
        listen: "127.0.0.1:0".to_string(),
        entries,
        entry_order: vec!["kimi1".to_string(), "ds1".to_string()],
        ..Default::default()
    })
    .unwrap();
    let secret = "sk-synthetic-header-test-9999";
    let mut secrets = std::collections::HashMap::new();
    secrets.insert("kimi1".to_string(), secret.to_string());
    let shim = server::start_with_secrets(cfg, None, secrets).unwrap();

    // GET /v1/models 与带 client_version 查询参数均返回 Codex 目录格式 { "models": [...] }
    for target in ["/v1/models", "/v1/models?client_version=0.180.0"] {
        let req = format!("GET {target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        let (ms, _, mbody) = raw_request(shim.addr(), req.as_bytes());
        assert_eq!(ms, 200);
        let mtext = String::from_utf8(mbody).unwrap();
        assert!(!mtext.contains(secret));
        let mjson: serde_json::Value = serde_json::from_str(&mtext).unwrap();
        assert!(mjson.get("data").is_none(), "不应再包含 OpenAI data 字段");
        assert!(
            mjson.get("object").is_none(),
            "不应再包含 OpenAI object 字段"
        );
        let models = mjson["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["slug"], "hcy-kimi1/kimi-k3");
        assert_eq!(models[0]["display_name"], "kimi-k3（Kimi 1）");
        assert_eq!(models[0]["context_window"], 1_000_000);
        assert_eq!(models[0]["priority"], 1000);
        assert_eq!(models[1]["slug"], "hcy-ds1/deepseek-flash");
        assert_eq!(models[1]["context_window"], 1_000_000);
        assert_eq!(models[1]["priority"], 1001);
    }

    {
        let lines = logs.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            lines.iter().any(|(lvl, msg)| *lvl == log::Level::Info
                && msg.contains("path=/v1/models")
                && msg.contains("status=200")
                && msg.contains("models_count=2")),
            "应记录 /v1/models INFO 日志：{lines:?}"
        );
    }

    // 聚合请求剥离官方账号与旧凭据请求头
    let body = br#"{"model":"hcy-kimi1/kimi-k3","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}]}"#;
    let req = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nAuthorization: Bearer official-token\r\nChatGPT-Account-Id: acct_123\r\nX-Api-Key: stale-x\r\nApi-Key: stale-a\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut full = req.into_bytes();
    full.extend_from_slice(body);
    let (st, _, _) = raw_request(shim.addr(), &full);
    assert_eq!(st, 200);
    let got = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        got.authorization.as_deref(),
        Some("Bearer sk-synthetic-header-test-9999")
    );
    assert!(
        got.leaked_headers.is_empty(),
        "不应泄露官方/旧凭据头：{:?}",
        got.leaked_headers
    );
    shim.shutdown();
}

#[test]
fn oversized_content_length_returns_413_without_upstream_call() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, rx) = start_echo_upstream();
    let shim = start_default(up, false);

    let too_big = server::MAX_REQUEST_BODY_BYTES + 1;
    let req = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {too_big}\r\nConnection: close\r\n\r\n"
    );
    let (status, _h, body) = raw_request(shim.addr(), req.as_bytes());
    assert_eq!(status, 413);
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("payload_too_large"), "{text}");
    assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
    shim.shutdown();
}

#[test]
fn compressed_content_encoding_returns_400_fail_closed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, rx) = start_echo_upstream();
    let shim = start_default(up, false);

    let payload = b"\x1f\x8b\x08\x00fake-gzip-bytes";
    let req = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let mut full = req.into_bytes();
    full.extend_from_slice(payload);
    let (status, _h, body) = raw_request(shim.addr(), &full);
    assert_eq!(status, 400);
    assert!(String::from_utf8(body)
        .unwrap()
        .contains("invalid_aggregated_model"));
    assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
    shim.shutdown();
}

#[test]
fn entry_stats_track_requests_rewrites_and_redacted_errors() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (up, _rx) = start_echo_upstream();
    let shim = start_default(up, true);

    let ok_body = br#"{"model":"hcy-e/m","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"ok"}]}]}"#;
    let (st1, _) = post_json_with_auth(shim.addr(), "/v1/responses", None, ok_body);
    assert_eq!(st1, 200);

    let rw_body = br#"{"model":"hcy-e/m","input":[{"type":"function_call_output","name":"send_message_to_thread","namespace":"codex_app","output":"hi"}]}"#;
    let (st2, _) = post_json_with_auth(shim.addr(), "/v1/responses", None, rw_body);
    assert_eq!(st2, 200);

    let (st3, _) = post_json_with_auth(
        shim.addr(),
        "/v1/err",
        None,
        br#"{"model":"hcy-e/m","input":[]}"#,
    );
    assert_eq!(st3, 401);

    let (hs, _, hbody) = raw_request(
        shim.addr(),
        b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(hs, 200);
    let health: serde_json::Value = serde_json::from_slice(&hbody).unwrap();
    let e_stats = &health["entry_stats"]["e"];
    assert_eq!(e_stats["requests"], 3);
    assert_eq!(e_stats["rewritten_requests"], 1);
    assert_eq!(e_stats["status_4xx"], 1);
    assert_eq!(e_stats["status_5xx"], 0);
    assert_eq!(e_stats["last_error_status"], 401);
    assert_eq!(e_stats["last_error_summary"], "invalid api key");
    assert!(health["entry_stats"].get("other").is_none());
    shim.shutdown();
}

#[test]
fn rejected_aggregated_request_logs_redacted_warn_without_body_or_auth() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let logs = captured_logs();
    logs.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let (up, rx) = start_echo_upstream();
    let shim = start_default(up, false);

    let body = br#"{"model":"gpt-6.3-astra","input":"SENSITIVE_PROMPT_TEXT_XYZ"}"#;
    let (status, resp) = post_json_with_auth(
        shim.addr(),
        "/v1/responses",
        Some("Bearer sk-should-never-log-999999"),
        body,
    );
    assert_eq!(status, 400);
    assert!(String::from_utf8(resp)
        .unwrap()
        .contains("invalid_aggregated_model"));
    assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());

    let lines = logs.lock().unwrap_or_else(|e| e.into_inner());
    assert!(
        lines.iter().any(|(lvl, msg)| *lvl == log::Level::Warn
            && msg.contains("status=400")
            && msg.contains("code=invalid_aggregated_model")
            && msg.contains("model=gpt-6.3-astra")),
        "应记录拒收 WARN 日志：{lines:?}"
    );
    for (_, msg) in lines.iter() {
        assert!(!msg.contains("SENSITIVE_PROMPT_TEXT_XYZ"));
        assert!(!msg.contains("sk-should-never-log-999999"));
    }

    let redacted = server::format_reject_log_line(
        "POST",
        "/v1/responses",
        400,
        "invalid_aggregated_model",
        Some("sk-secret-1234567890\nINJECT"),
    );
    assert!(!redacted.contains("sk-secret-1234567890"));
    assert!(redacted.contains("sk-***"));
    assert!(!redacted.contains('\n'));

    shim.shutdown();
}
