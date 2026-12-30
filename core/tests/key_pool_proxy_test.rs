//! 单入口 Key 池端到端代理测试：本地 mock 上游 + 真实代理 TCP 客户端（不访问真实上游）。

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use halcyon_core::config::{
    BalanceCfg, Config, EntryKeyMeta, EntryModel, Preset, ResolvedConfig, UpstreamEntry,
};
use halcyon_core::key_pool::KeyPoolState;
use halcyon_core::server;

static SERIAL: Mutex<()> = Mutex::new(());

const KEY_A: &str = "sk-key-a-aaaaaaaaaaaa";
const KEY_B: &str = "sk-key-b-bbbbbbbbbbbb";

#[derive(Debug, Clone)]
struct CapturedReq {
    path: String,
    authorization: Option<String>,
    leaked_headers: Vec<String>,
    body: Vec<u8>,
}

struct MockReply {
    status: u16,
    body: Vec<u8>,
    content_type: &'static str,
    extra: Vec<(String, String)>,
    close_delimited: bool,
}

impl MockReply {
    fn json(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.as_bytes().to_vec(),
            content_type: "application/json",
            extra: Vec::new(),
            close_delimited: false,
        }
    }
}

struct MockUpstream {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<CapturedReq>>>,
    balance_hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl MockUpstream {
    fn responses(&self) -> Vec<CapturedReq> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| !r.path.contains("usages") && !r.path.contains("quota"))
            .cloned()
            .collect()
    }
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn start_mock<F>(handler: F) -> MockUpstream
where
    F: Fn(&CapturedReq) -> MockReply + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let handler = Arc::new(handler);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let balance_hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let reqs_bg = requests.clone();
    let bal_bg = balance_hits.clone();

    let join = thread::spawn(move || {
        while !stop_bg.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let h = handler.clone();
                    let rq = reqs_bg.clone();
                    let bh = bal_bg.clone();
                    thread::spawn(move || {
                        // 非阻塞监听 accept 出的 socket 在 Windows 上可能继承非阻塞模式，必须显式切回阻塞。
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(match stream.try_clone() {
                            Ok(s) => s,
                            Err(_) => return,
                        });
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            let mut parts = line.split_whitespace();
                            let _method = parts.next().unwrap_or("");
                            let req_path = parts.next().unwrap_or("").to_string();
                            let mut content_len = 0usize;
                            let mut authorization = None;
                            let mut leaked_headers = Vec::new();
                            loop {
                                line.clear();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':') {
                                    let lk = k.trim().to_ascii_lowercase();
                                    let val = v.trim().to_string();
                                    match lk.as_str() {
                                        "content-length" => content_len = val.parse().unwrap_or(0),
                                        "authorization" => authorization = Some(val),
                                        "chatgpt-account-id"
                                        | "x-api-key"
                                        | "api-key"
                                        | "proxy-authorization" => {
                                            leaked_headers.push(format!("{lk}: {val}"))
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            let mut body = vec![0u8; content_len];
                            if reader.read_exact(&mut body).is_err() {
                                break;
                            }
                            if req_path.contains("usages") || req_path.contains("quota") {
                                bh.fetch_add(1, Ordering::SeqCst);
                            }
                            let cap = CapturedReq {
                                path: req_path,
                                authorization,
                                leaked_headers,
                                body,
                            };
                            rq.lock().unwrap().push(cap.clone());
                            let reply = h(&cap);
                            let close_conn = reply.close_delimited;
                            let reason = match reply.status {
                                200 => "OK",
                                401 => "Unauthorized",
                                403 => "Forbidden",
                                413 => "Payload Too Large",
                                429 => "Too Many Requests",
                                500 => "Internal Server Error",
                                503 => "Service Unavailable",
                                _ => "Status",
                            };
                            let mut head = if reply.close_delimited {
                                format!(
                                    "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nConnection: close\r\n",
                                    reply.status, reason, reply.content_type
                                )
                            } else {
                                format!(
                                    "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
                                    reply.status,
                                    reason,
                                    reply.content_type,
                                    reply.body.len()
                                )
                            };
                            for (k, v) in reply.extra {
                                head.push_str(&format!("{k}: {v}\r\n"));
                            }
                            head.push_str("\r\n");
                            if stream.write_all(head.as_bytes()).is_err()
                                || stream.write_all(&reply.body).is_err()
                                || stream.flush().is_err()
                            {
                                return;
                            }
                            if close_conn {
                                break;
                            }
                        }
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                        let _ = reader
                            .get_mut()
                            .set_read_timeout(Some(Duration::from_millis(200)));
                        let mut sink = Vec::new();
                        let _ = reader.read_to_end(&mut sink);
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    MockUpstream {
        addr,
        requests,
        balance_hits,
        stop,
        join: Some(join),
    }
}
fn build_cfg(upstream_addr: SocketAddr, keys: Vec<EntryKeyMeta>, preset: Preset) -> ResolvedConfig {
    let mut entries = BTreeMap::new();
    entries.insert(
        "pool".to_string(),
        UpstreamEntry {
            display_name: "Pool".to_string(),
            enabled: true,
            preset: Some(preset),
            upstream: format!("http://{upstream_addr}/v1"),
            models: vec![EntryModel {
                id: "m".to_string(),
                ..Default::default()
            }],
            keys: if keys.is_empty() { None } else { Some(keys) },
            balance: Some(BalanceCfg {
                url: Some(format!("http://{upstream_addr}/usages")),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    ResolvedConfig::try_from(Config {
        listen: "127.0.0.1:0".to_string(),
        entries,
        ..Default::default()
    })
    .unwrap()
}

fn kmeta(id: &str, priority: i64) -> EntryKeyMeta {
    EntryKeyMeta {
        id: id.to_string(),
        label: id.to_string(),
        enabled: true,
        priority,
    }
}

fn http_post_proxy(
    proxy_addr: SocketAddr,
    body: &serde_json::Value,
    extra_headers: &[(&str, &str)],
) -> (u16, String, Vec<u8>) {
    let raw_body = serde_json::to_string(body).unwrap();
    let mut stream = TcpStream::connect(proxy_addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut head = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n",
        raw_body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(raw_body.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    parse_http_response(&raw)
}

fn parse_http_response(raw: &[u8]) -> (u16, String, Vec<u8>) {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP 响应缺少头部结束符");
    let head = String::from_utf8_lossy(&raw[..sep]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body_raw = &raw[sep + 4..];
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < body_raw.len() {
            let Some(line_end) = body_raw[pos..].windows(2).position(|w| w == b"\r\n") else {
                break;
            };
            let size_str = String::from_utf8_lossy(&body_raw[pos..pos + line_end]);
            let size_hex = size_str.split(';').next().unwrap_or("0").trim();
            let Ok(size) = usize::from_str_radix(size_hex, 16) else {
                break;
            };
            pos += line_end + 2;
            if size == 0 || pos + size > body_raw.len() {
                break;
            }
            out.extend_from_slice(&body_raw[pos..pos + size]);
            pos += size + 2;
        }
        (status, head, out)
    } else {
        (status, head, body_raw.to_vec())
    }
}

fn quota_429_body(msg: &str) -> String {
    serde_json::json!({
        "error": { "type": "insufficient_quota", "code": "insufficient_quota", "message": msg }
    })
    .to_string()
}

#[test]
fn quota_error_switches_once_maps_after_success_and_isolates_auth() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mock = start_mock(|req| {
        if req.authorization.as_ref() == Some(&format!("Bearer {KEY_A}")) {
            let mut r = MockReply::json(429, &quota_429_body("key A quota exhausted"));
            r.extra.push(("Retry-After".to_string(), "90".to_string()));
            r
        } else if req.authorization.as_ref() == Some(&format!("Bearer {KEY_B}")) {
            MockReply::json(200, r#"{"servedBy":"B"}"#)
        } else {
            MockReply::json(401, r#"{"error":"unexpected key"}"#)
        }
    });
    let keys = vec![kmeta("k1", 0), kmeta("k2", 1)];
    let cfg = build_cfg(mock.addr, keys, Preset::Generic);
    let mut initial = HashMap::new();
    initial.insert("pool".to_string(), KEY_A.to_string()); // 故意给旧表 A，池表再指定 k1/k2
    let handle = server::start_with_secrets(cfg, None, initial).unwrap();
    let pool = KeyPoolState::shared();
    let mut pool_secrets = HashMap::new();
    pool_secrets.insert(("pool".to_string(), "k1".to_string()), KEY_A.to_string());
    pool_secrets.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    handle.configure_pool(pool.clone(), pool_secrets);

    let body =
        serde_json::json!({"model": "hcy-pool/m", "prompt_cache_key": "sess-1", "input": "ping"});
    let inbound = [
        ("Authorization", "Bearer OFFICIAL-CHATGPT-TOKEN"),
        ("chatgpt-account-id", "official-account-id"),
        ("x-api-key", "inbound-x-api-key"),
        ("api-key", "inbound-api-key"),
    ];
    let (status, _head, resp_body) = http_post_proxy(handle.addr(), &body, &inbound);
    assert_eq!(
        status,
        200,
        "备用 Key 应成功返回，body={}",
        String::from_utf8_lossy(&resp_body)
    );
    assert!(String::from_utf8_lossy(&resp_body).contains("servedBy"));

    {
        let reqs = mock.responses();
        assert_eq!(reqs.len(), 2, "第一次失败 + 切换一次 = 共 2 次上游请求");
        assert_eq!(
            reqs[0].authorization.as_ref(),
            Some(&format!("Bearer {KEY_A}"))
        );
        assert_eq!(
            reqs[1].authorization.as_ref(),
            Some(&format!("Bearer {KEY_B}"))
        );
        for r in &reqs {
            assert!(
                r.leaked_headers.is_empty(),
                "入站凭据头未剥离：{:?}",
                r.leaked_headers
            );
            assert!(!String::from_utf8_lossy(&r.body).contains("OFFICIAL-CHATGPT-TOKEN"));
        }
    }
    {
        let p = pool.lock().unwrap();
        assert_eq!(
            p.current_mapping("pool", &body, "m").as_deref(),
            Some("k2"),
            "备用成功后映射更新为 k2"
        );
        assert!(
            p.key_has_active_cooldown("pool", "k1", now_ms()),
            "失败的 k1 记录冷却"
        );
    }

    // 下一次同 stableId 请求直接用 k2（不重复先打 A）。
    let (s2, _, b2) = http_post_proxy(handle.addr(), &body, &inbound);
    assert_eq!(s2, 200, "body={}", String::from_utf8_lossy(&b2));
    assert!(String::from_utf8_lossy(&b2).contains("servedBy"));
    {
        let reqs = mock.responses();
        assert_eq!(reqs.len(), 3);
        assert_eq!(
            reqs[2].authorization.as_ref(),
            Some(&format!("Bearer {KEY_B}"))
        );
    }
    // 路由全程不自行请求额度接口。
    assert_eq!(mock.balance_hits.load(Ordering::SeqCst), 0);
    handle.shutdown();
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[test]
fn non_quota_errors_never_switch_and_preserve_original_body() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mode: Arc<Mutex<(u16, String)>> = Arc::new(Mutex::new((429, String::new())));
    let mode_bg = mode.clone();
    let mock = start_mock(move |req| {
        if req.authorization.as_ref() == Some(&format!("Bearer {KEY_A}")) {
            let m = mode_bg.lock().unwrap();
            MockReply::json(m.0, &m.1)
        } else {
            MockReply::json(200, r#"{"servedBy":"B"}"#)
        }
    });
    let cfg = build_cfg(
        mock.addr,
        vec![kmeta("k1", 0), kmeta("k2", 1)],
        Preset::Generic,
    );
    let handle = server::start_with_secrets(cfg, None, HashMap::new()).unwrap();
    let pool = KeyPoolState::shared();
    let mut ps = HashMap::new();
    ps.insert(("pool".to_string(), "k1".to_string()), KEY_A.to_string());
    ps.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    handle.configure_pool(pool.clone(), ps);

    let cases = vec![
        (429u16, r#"{"error":{"type":"rate_limit_error","code":"rate_limit_exceeded","message":"Rate limit reached for requests"}}"#.to_string()),
        (401, r#"{"error":{"message":"invalid token"}}"#.to_string()),
        (403, r#"{"error":{"message":"forbidden"}}"#.to_string()),
        (413, r#"{"error":{"message":"payload too large"}}"#.to_string()),
        (500, r#"{"error":{"message":"internal error"}}"#.to_string()),
        (503, r#"{"error":{"message":"service unavailable"}}"#.to_string()),
    ];
    for (i, (code, body_str)) in cases.into_iter().enumerate() {
        *mode.lock().unwrap() = (code, body_str.clone());
        let before = mock.responses().len();
        let req_body =
            serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":format!("nq-{i}")});
        let (status, _h, got_body) = http_post_proxy(handle.addr(), &req_body, &[]);
        assert_eq!(status, code, "非配额状态 {code} 原样返回");
        assert_eq!(
            String::from_utf8_lossy(&got_body),
            body_str,
            "错误正文原样保留"
        );
        let after = mock.responses().len();
        assert_eq!(
            after - before,
            1,
            "非配额错误绝不切换 Key（上游只收到 1 次）"
        );
        let p = pool.lock().unwrap();
        assert!(
            !p.key_has_active_cooldown("pool", "k1", now_ms()),
            "非配额错误不得给 k1 记冷却"
        );
        assert_ne!(
            p.current_mapping("pool", &req_body, "m").as_deref(),
            Some("k2")
        );
    }
    handle.shutdown();
}

#[test]
fn streaming_after_bytes_sent_never_switches() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mock = start_mock(|req| {
        if req.authorization.as_ref() == Some(&format!("Bearer {KEY_A}")) {
            // 200 流已开始输出，且流内带有 quota 错误字样后中断连接（无结束 chunk）。
            MockReply {
                status: 200,
                body: b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\ndata: {\"type\":\"error\",\"error\":{\"code\":\"insufficient_quota\"}}\n\n".to_vec(),
                content_type: "text/event-stream",
                extra: Vec::new(),
                close_delimited: true,
            }
        } else {
            MockReply::json(200, r#"{"servedBy":"B"}"#)
        }
    });
    let cfg = build_cfg(
        mock.addr,
        vec![kmeta("k1", 0), kmeta("k2", 1)],
        Preset::Generic,
    );
    let handle = server::start_with_secrets(cfg, None, HashMap::new()).unwrap();
    let pool = KeyPoolState::shared();
    let mut ps = HashMap::new();
    ps.insert(("pool".to_string(), "k1".to_string()), KEY_A.to_string());
    ps.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    handle.configure_pool(pool.clone(), ps);

    let body =
        serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":"stream-1","stream":true});
    let (status, head, got) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(status, 200);
    assert!(head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked"));
    let text = String::from_utf8_lossy(&got);
    assert!(text.contains("partial") && text.contains("insufficient_quota"));
    assert_eq!(mock.responses().len(), 1, "一旦开始流式输出绝不换 Key 重试");
    assert!(!pool
        .lock()
        .unwrap()
        .key_has_active_cooldown("pool", "k1", now_ms()));
    handle.shutdown();
}

#[test]
fn backup_cooling_returns_original_quota_error_then_snapshot_recovers() {
    use halcyon_core::balance::{Provider, QuotaRow};
    use halcyon_core::key_pool::WindowKind;

    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mock = start_mock(|req| {
        if req.authorization.as_ref() == Some(&format!("Bearer {KEY_A}")) {
            let mut r = MockReply::json(429, &quota_429_body("KEY-A-ORIGINAL-QUOTA"));
            r.extra.push(("Retry-After".to_string(), "45".to_string()));
            r
        } else {
            MockReply::json(200, r#"{"servedBy":"B"}"#)
        }
    });
    let cfg = build_cfg(
        mock.addr,
        vec![kmeta("k1", 0), kmeta("k2", 1)],
        Preset::Kimi,
    );
    let handle = server::start_with_secrets(cfg, None, HashMap::new()).unwrap();
    let pool = KeyPoolState::shared();
    let mut ps = HashMap::new();
    ps.insert(("pool".to_string(), "k1".to_string()), KEY_A.to_string());
    ps.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    handle.configure_pool(pool.clone(), ps);

    let month_row = |pct: i64| QuotaRow {
        label: "月编程额度".to_string(),
        pct: Some(pct),
        reset: None,
        reset_at_ms: None,
        window_secs: Some(2_592_000),
        detail: None,
    };
    let now = now_ms();
    {
        let mut p = pool.lock().unwrap();
        p.put_snapshot(
            "pool",
            "k1",
            vec![month_row(20)],
            "ok".into(),
            Some(now),
            Provider::Kimi,
            now,
        );
        p.put_snapshot(
            "pool",
            "k2",
            vec![month_row(20)],
            "ok".into(),
            Some(now),
            Provider::Kimi,
            now,
        );
        // k2 预先进入无 reset 冷却（冷却到下一次快照更新）。
        p.record_quota_cooldown("pool", "k2", WindowKind::MonthCode, now);
        assert!(p.key_has_active_cooldown("pool", "k2", now_ms()));
    }

    let body = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":"cool-sess"});
    let (status, head, got) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(status, 429);
    assert!(
        String::from_utf8_lossy(&got).contains("KEY-A-ORIGINAL-QUOTA"),
        "返回原始配额错误正文"
    );
    assert!(
        head.to_ascii_lowercase().contains("retry-after: 45"),
        "保留上游恢复信息 Retry-After"
    );
    assert_eq!(
        mock.responses().len(),
        1,
        "备用冷却时不应打备用上游，也不二次重试"
    );

    // 下一次轮询写入新快照（seq 前进）解除无 reset 冷却。
    let later = now_ms() + 50;
    pool.lock().unwrap().put_snapshot(
        "pool",
        "k2",
        vec![month_row(10)],
        "ok".to_string(),
        Some(later),
        Provider::Kimi,
        later,
    );
    assert!(!pool
        .lock()
        .unwrap()
        .key_has_active_cooldown("pool", "k2", later + 1));

    // 新会话请求：k1 仍在冷却，k2 已恢复 -> 直接路由到 k2。
    let body2 = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":"cool-sess-next"});
    let (s2, _h2, b2) = http_post_proxy(handle.addr(), &body2, &[]);
    assert_eq!(s2, 200, "body={}", String::from_utf8_lossy(&b2));
    assert!(String::from_utf8_lossy(&b2).contains("servedBy"));
    let reqs = mock.responses();
    assert_eq!(
        reqs[reqs.len() - 1].authorization.as_ref(),
        Some(&format!("Bearer {KEY_B}"))
    );
    handle.shutdown();
}

#[test]
fn legacy_single_key_unchanged_and_missing_key_fails_closed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mode: Arc<Mutex<u16>> = Arc::new(Mutex::new(200));
    let mode_bg = mode.clone();
    let mock = start_mock(move |req| {
        let st = *mode_bg.lock().unwrap();
        if st == 200 {
            assert_eq!(req.authorization.as_ref(), Some(&format!("Bearer {KEY_A}")));
            MockReply::json(200, r#"{"ok":"legacy"}"#)
        } else {
            MockReply::json(429, &quota_429_body("legacy quota"))
        }
    });
    let cfg = build_cfg(mock.addr, Vec::new(), Preset::Generic);
    let mut initial = HashMap::new();
    initial.insert("pool".to_string(), KEY_A.to_string());
    let handle = server::start_with_secrets(cfg, None, initial).unwrap();

    let body = serde_json::json!({"model":"hcy-pool/m","input":"legacy"});
    let inbound = [("Authorization", "Bearer PROXY_MANAGED")];
    let (s1, _h1, b1) = http_post_proxy(handle.addr(), &body, &inbound);
    assert_eq!(s1, 200);
    assert_eq!(String::from_utf8_lossy(&b1), r#"{"ok":"legacy"}"#);
    assert!(mock.requests.lock().unwrap()[0].leaked_headers.is_empty());

    *mode.lock().unwrap() = 429;
    let before = mock.responses().len();
    let (s2, _h2, b2) = http_post_proxy(handle.addr(), &body, &inbound);
    assert_eq!(s2, 429);
    assert!(String::from_utf8_lossy(&b2).contains("legacy quota"));
    assert_eq!(
        mock.responses().len() - before,
        1,
        "单 Key 配额错误不反复重试"
    );
    handle.shutdown();

    // 缺失托管 Key：fail closed 401 且不发上游。
    let cfg2 = build_cfg(mock.addr, Vec::new(), Preset::Generic);
    let handle2 = server::start_with_secrets(cfg2, None, HashMap::new()).unwrap();
    let before2 = mock.responses().len();
    let (s3, _h3, b3) = http_post_proxy(handle2.addr(), &body, &inbound);
    assert_eq!(s3, 401);
    assert!(String::from_utf8_lossy(&b3).contains("missing_entry_api_key"));
    assert_eq!(mock.responses().len(), before2, "缺失 Key 绝不请求上游");
    handle2.shutdown();
}

#[test]
fn backup_also_quota_fails_no_second_switch_and_keeps_old_mapping() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mock = start_mock(|req| {
        if req.authorization.as_ref() == Some(&format!("Bearer {KEY_A}")) {
            MockReply::json(429, &quota_429_body("quota-from-A"))
        } else if req.authorization.as_ref() == Some(&format!("Bearer {KEY_B}")) {
            MockReply::json(429, &quota_429_body("quota-from-B"))
        } else {
            MockReply::json(401, "unknown key")
        }
    });
    let cfg = build_cfg(
        mock.addr,
        vec![kmeta("k1", 0), kmeta("k2", 1)],
        Preset::Generic,
    );
    let handle = server::start_with_secrets(cfg, None, HashMap::new()).unwrap();
    let pool = KeyPoolState::shared();
    let mut ps = HashMap::new();
    ps.insert(("pool".to_string(), "k1".to_string()), KEY_A.to_string());
    ps.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    handle.configure_pool(pool.clone(), ps);

    let body = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":"double-fail"});
    let (status, _h, got) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(status, 429);
    assert!(
        String::from_utf8_lossy(&got).contains("quota-from-B"),
        "最多切换一次后回传备用响应"
    );
    let reqs = mock.responses();
    assert_eq!(reqs.len(), 2, "首次 + 最多一次切换 = 2 次上游调用");
    let p = pool.lock().unwrap();
    assert_eq!(
        p.current_mapping("pool", &body, "m").as_deref(),
        Some("k1"),
        "备用未成功（非 <400）不得更新映射到 k2"
    );
    assert!(p.key_has_active_cooldown("pool", "k1", now_ms()));
    handle.shutdown();
}

#[test]
fn p1k_replacing_key_clears_old_cooldown_snapshot_and_preserves_other_slots() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    const KEY_C: &str = "sk-key-c-cccccccccccc";
    const KEY_K2: &str = "sk-k2-ffffffffffff";
    let mock = start_mock(|req| match req.authorization.as_deref() {
        Some(a) if a == format!("Bearer {KEY_A}") => {
            MockReply::json(429, &quota_429_body("key A quota exhausted"))
        }
        Some(a) if a == format!("Bearer {KEY_B}") => MockReply::json(200, r#"{"servedBy":"B"}"#),
        Some(a) if a == format!("Bearer {KEY_C}") => MockReply::json(200, r#"{"servedBy":"C"}"#),
        _ => MockReply::json(401, r#"{"error":"unexpected key"}"#),
    });
    let cfg = build_cfg(mock.addr, vec![kmeta("default", 0)], Preset::Generic);
    let mut initial = HashMap::new();
    initial.insert("pool".to_string(), KEY_A.to_string());
    let handle = server::start_with_secrets(cfg, None, initial).unwrap();
    let pool = KeyPoolState::shared();
    let mut pool_secrets = HashMap::new();
    pool_secrets.insert(
        ("pool".to_string(), "default".to_string()),
        KEY_A.to_string(),
    );
    handle.configure_pool(pool.clone(), pool_secrets);

    let body1 =
        serde_json::json!({"model": "hcy-pool/m", "prompt_cache_key": "p1k-s1", "input": "ping"});
    let (s1, _, b1) = http_post_proxy(handle.addr(), &body1, &[]);
    assert_eq!(
        s1,
        429,
        "expected upstream 429, got body={} reqs={:?}",
        String::from_utf8_lossy(&b1),
        mock.responses()
    );
    assert_eq!(mock.responses().len(), 1, "首次请求应到达上游");
    assert!(pool
        .lock()
        .unwrap()
        .key_has_active_cooldown("pool", "default", now_ms()));
    let hits_before = mock.responses().len();
    let body_blocked =
        serde_json::json!({"model": "hcy-pool/m", "prompt_cache_key": "p1k-s2", "input": "ping"});
    let (s_blocked, _, _) = http_post_proxy(handle.addr(), &body_blocked, &[]);
    assert_eq!(s_blocked, 429, "旧 Key 冷却中同槽不可选");
    assert_eq!(mock.responses().len(), hits_before, "冷却拦截不得打上游");

    handle.set_entry_key_secret("pool", "default", Some(KEY_B.to_string()));
    let body_b =
        serde_json::json!({"model": "hcy-pool/m", "prompt_cache_key": "p1k-s3", "input": "ping"});
    let (s_b, _, b_b) = http_post_proxy(handle.addr(), &body_b, &[]);
    assert_eq!(
        s_b,
        200,
        "换 Key 后旧冷却不得继续封锁同槽新 Key: {}",
        String::from_utf8_lossy(&b_b)
    );
    assert!(String::from_utf8_lossy(&b_b).contains("\"servedBy\":\"B\""));
    assert_eq!(
        mock.responses()
            .last()
            .and_then(|r| r.authorization.as_deref()),
        Some(format!("Bearer {KEY_B}").as_str())
    );

    let seed_exhausted = |p: &mut KeyPoolState, kid: &str| {
        let row = halcyon_core::balance::QuotaRow {
            label: "5h 额度".to_string(),
            pct: Some(100),
            reset: None,
            reset_at_ms: Some(now_ms() + 3_600_000),
            window_secs: Some(18_000),
            detail: None,
        };
        p.put_snapshot(
            "pool",
            kid,
            vec![row],
            "ok".to_string(),
            Some(now_ms()),
            halcyon_core::balance::Provider::Glm,
            now_ms(),
        );
    };
    seed_exhausted(&mut pool.lock().unwrap(), "default");
    handle.set_entry_key_secret("pool", "default", Some(KEY_B.to_string()));
    assert!(
        pool.lock().unwrap().snapshot("pool", "default").is_some(),
        "同一凭据重复设置不应清空已知额度快照"
    );
    let body_b2 =
        serde_json::json!({"model": "hcy-pool/m", "prompt_cache_key": "p1k-s4", "input": "ping"});
    let (s_exh, _, _) = http_post_proxy(handle.addr(), &body_b2, &[]);
    assert_eq!(s_exh, 429, "同凭据已知耗尽窗口仍应避开");

    handle.set_entry_key_secret("pool", "default", Some(KEY_C.to_string()));
    assert!(
        pool.lock().unwrap().snapshot("pool", "default").is_none(),
        "换 Key 后旧额度快照必须失效"
    );
    let body_c =
        serde_json::json!({"model": "hcy-pool/m", "prompt_cache_key": "p1k-s5", "input": "ping"});
    let (s_c, _, _) = http_post_proxy(handle.addr(), &body_c, &[]);
    assert_eq!(s_c, 200, "换 Key 后旧耗尽窗口不得继续封锁新 Key");

    {
        let mut p = pool.lock().unwrap();
        seed_exhausted(&mut p, "default");
        p.record_quota_cooldown(
            "pool",
            "default",
            halcyon_core::key_pool::WindowKind::FiveHour,
            now_ms(),
        );
    }
    handle.set_entry_key_secret("pool", "k2", Some(KEY_K2.to_string()));
    seed_exhausted(&mut pool.lock().unwrap(), "k2");
    let mut ps2 = HashMap::new();
    ps2.insert(
        ("pool".to_string(), "default".to_string()),
        KEY_B.to_string(),
    );
    ps2.insert(("pool".to_string(), "k2".to_string()), KEY_K2.to_string());
    handle.configure_pool(pool.clone(), ps2);
    {
        let p = pool.lock().unwrap();
        assert!(p.snapshot("pool", "default").is_none());
        assert!(!p.key_has_active_cooldown("pool", "default", now_ms()));
        assert!(
            p.snapshot("pool", "k2").is_some(),
            "未变化的 k2 快照必须保留"
        );
    }

    handle.set_entry_secret("pool", None);
    assert!(pool.lock().unwrap().snapshot("pool", "default").is_none());
    handle.shutdown();
}
#[test]
fn p1k_inflight_429_after_key_rotation_no_old_cooldown_new_session_200() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let old_started = Arc::new(AtomicBool::new(false));
    let release_old = Arc::new(AtomicBool::new(false));
    let old_started_bg = old_started.clone();
    let release_old_bg = release_old.clone();
    let mock = start_mock(move |req| {
        if req.authorization.as_deref() == Some(format!("Bearer {KEY_A}").as_str()) {
            old_started_bg.store(true, Ordering::SeqCst);
            let t0 = std::time::Instant::now();
            while !release_old_bg.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(10) {
                thread::sleep(Duration::from_millis(5));
            }
            MockReply::json(429, &quota_429_body("old key A monthly quota exhausted"))
        } else if req.authorization.as_deref() == Some(format!("Bearer {KEY_B}").as_str()) {
            MockReply::json(200, r#"{"servedBy":"B"}"#)
        } else {
            MockReply::json(401, r#"{"error":"unexpected key"}"#)
        }
    });
    let cfg = build_cfg(mock.addr, vec![kmeta("default", 0)], Preset::Generic);
    let mut initial = HashMap::new();
    initial.insert("pool".to_string(), KEY_A.to_string());
    let handle = server::start_with_secrets(cfg, None, initial).unwrap();
    let pool = KeyPoolState::shared();
    let mut ps = HashMap::new();
    ps.insert(
        ("pool".to_string(), "default".to_string()),
        KEY_A.to_string(),
    );
    handle.configure_pool(pool.clone(), ps);

    let addr = handle.addr();
    let body_old = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":"p1k-inflight-old","input":"ping"});
    let t_old = thread::spawn(move || http_post_proxy(addr, &body_old, &[]));

    let t0 = std::time::Instant::now();
    while !old_started.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        old_started.load(Ordering::SeqCst),
        "旧 Key 上游请求已进入等待"
    );

    // 在途期间替换 default 凭据 A -> B。
    handle.set_entry_key_secret("pool", "default", Some(KEY_B.to_string()));
    release_old.store(true, Ordering::SeqCst);
    let (s_inflight, _, _) = t_old.join().unwrap();
    assert_eq!(s_inflight, 429, "在途旧请求可回传原 429 结果");

    assert!(
        !pool
            .lock()
            .unwrap()
            .key_has_active_cooldown("pool", "default", now_ms()),
        "凭据已变更后，旧请求返回的配额 429 不得写入旧冷却"
    );

    let body_new = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":"p1k-inflight-new","input":"ping"});
    let (s_new, _, b_new) = http_post_proxy(handle.addr(), &body_new, &[]);
    assert_eq!(
        s_new,
        200,
        "换 Key 后新会话应 200（不被旧请求迟到 429 冷却封锁）: {}",
        String::from_utf8_lossy(&b_new)
    );
    assert_eq!(
        mock.responses().len(),
        2,
        "旧上游 1 次 + 新会话真实打上游 1 次"
    );
    assert_eq!(
        mock.responses()
            .last()
            .and_then(|r| r.authorization.as_deref()),
        Some(format!("Bearer {KEY_B}").as_str())
    );
    handle.shutdown();
}

#[test]
fn p1k_inflight_backup_200_after_backup_rotation_no_commit_mapping() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    const KEY_B_NEW: &str = "sk-key-b2-eeeeeeeeeeee";
    let k2_started = Arc::new(AtomicBool::new(false));
    let release_k2 = Arc::new(AtomicBool::new(false));
    let k2_started_bg = k2_started.clone();
    let release_k2_bg = release_k2.clone();
    let mock = start_mock(move |req| {
        if req.authorization.as_deref() == Some(format!("Bearer {KEY_A}").as_str()) {
            MockReply::json(429, &quota_429_body("k1 monthly quota exhausted"))
        } else if req.authorization.as_deref() == Some(format!("Bearer {KEY_B}").as_str()) {
            k2_started_bg.store(true, Ordering::SeqCst);
            let t0 = std::time::Instant::now();
            while !release_k2_bg.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(10) {
                thread::sleep(Duration::from_millis(5));
            }
            MockReply::json(200, r#"{"servedBy":"B"}"#)
        } else {
            MockReply::json(401, r#"{"error":"unexpected key"}"#)
        }
    });
    let keys = vec![kmeta("k1", 0), kmeta("k2", 1)];
    let cfg = build_cfg(mock.addr, keys, Preset::Generic);
    let mut initial = HashMap::new();
    initial.insert("pool".to_string(), KEY_A.to_string());
    let handle = server::start_with_secrets(cfg, None, initial).unwrap();
    let pool = KeyPoolState::shared();
    let mut ps = HashMap::new();
    ps.insert(("pool".to_string(), "k1".to_string()), KEY_A.to_string());
    ps.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    handle.configure_pool(pool.clone(), ps);

    let addr = handle.addr();
    let body = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":"p1k-backup-commit","input":"ping"});
    let body_cb = body.clone();
    let t_req = thread::spawn(move || http_post_proxy(addr, &body_cb, &[]));

    let t0 = std::time::Instant::now();
    while !k2_started.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(k2_started.load(Ordering::SeqCst), "备用 k2 上游请求已在途");

    // 备用 Key k2 自身在途期间换凭据：其响应不得提交旧 k2 的粘性映射。
    handle.set_entry_key_secret("pool", "k2", Some(KEY_B_NEW.to_string()));
    release_k2.store(true, Ordering::SeqCst);
    let (s, _, _) = t_req.join().unwrap();
    assert_eq!(s, 200, "在途备用请求本身返回 200 可回传客户端");
    assert_eq!(
        pool.lock()
            .unwrap()
            .current_mapping("pool", &body, "m")
            .as_deref(),
        Some("k1"),
        "备用尝试期间凭据已变，不得 commit_mapping 覆盖粘性映射"
    );
    handle.shutdown();
}

#[test]
fn p1k_configure_pool_first_bind_restart_and_same_handle_reconfigure() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let pool = KeyPoolState::shared();
    {
        let mut p = pool.lock().unwrap();
        let row = halcyon_core::balance::QuotaRow {
            label: "5h 额度".to_string(),
            pct: Some(20),
            reset: None,
            reset_at_ms: Some(now_ms() + 3_600_000),
            window_secs: Some(18_000),
            detail: None,
        };
        for kid in ["default", "k2"] {
            p.put_snapshot(
                "pool",
                kid,
                vec![row.clone()],
                "ok".to_string(),
                Some(now_ms()),
                halcyon_core::balance::Provider::Glm,
                now_ms(),
            );
            p.record_quota_cooldown(
                "pool",
                kid,
                halcyon_core::key_pool::WindowKind::FiveHour,
                now_ms(),
            );
        }
    }
    let gen_before = pool.lock().unwrap().key_generation("pool", "k2");
    let cfg1 = build_cfg(
        addr,
        vec![kmeta("default", 0), kmeta("k2", 1)],
        Preset::Generic,
    );
    let cfg2 = build_cfg(
        addr,
        vec![kmeta("default", 0), kmeta("k2", 1)],
        Preset::Generic,
    );
    let mut default_map = HashMap::new();
    default_map.insert("pool".to_string(), KEY_A.to_string());
    let mut pool_map = HashMap::new();
    pool_map.insert(
        ("pool".to_string(), "default".to_string()),
        KEY_A.to_string(),
    );
    pool_map.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());

    // 首次启动绑定共享池：不改动代次/冷却/快照。
    let h1 = server::start_with_secrets(cfg1, None, default_map.clone()).unwrap();
    h1.configure_pool(pool.clone(), pool_map.clone());
    {
        let p = pool.lock().unwrap();
        assert_eq!(p.key_generation("pool", "k2"), gen_before);
        assert!(p.key_has_active_cooldown("pool", "k2", now_ms()));
        assert!(p.snapshot("pool", "k2").is_some());
    }

    // restart_server：新 handle 首次 configure_pool 原样配置，跨重启代次与冷却保持。
    h1.shutdown();
    let h2 = server::start_with_secrets(cfg2, None, default_map).unwrap();
    h2.configure_pool(pool.clone(), pool_map.clone());
    {
        let p = pool.lock().unwrap();
        assert_eq!(
            p.key_generation("pool", "k2"),
            gen_before,
            "新 handle 首次绑定原样配置不得把 k2 代次 +1"
        );
        assert!(
            p.key_has_active_cooldown("pool", "k2", now_ms()),
            "重启原样配置不得清空 k2 冷却"
        );
        assert!(p.snapshot("pool", "k2").is_some());
        assert!(p.snapshot("pool", "default").is_some());
    }

    // 同 handle 二次 configure_pool 且 k2 凭据实际变化：仅失效 k2，保留 default。
    let mut changed_map = pool_map.clone();
    changed_map.insert(
        ("pool".to_string(), "k2".to_string()),
        "sk-k2-new-9999999999".to_string(),
    );
    h2.configure_pool(pool.clone(), changed_map);
    {
        let p = pool.lock().unwrap();
        assert_ne!(p.key_generation("pool", "k2"), gen_before);
        assert!(!p.key_has_active_cooldown("pool", "k2", now_ms()));
        assert!(p.snapshot("pool", "k2").is_none());
        assert!(p.snapshot("pool", "default").is_some());
    }
    h2.shutdown();
}
fn p1pr_month_row(pct: i64, reset_offset_ms: i64, now: i64) -> halcyon_core::balance::QuotaRow {
    halcyon_core::balance::QuotaRow {
        label: "月总额度".to_string(),
        pct: Some(pct),
        reset: None,
        reset_at_ms: Some(now + reset_offset_ms),
        window_secs: Some(2_592_000),
        detail: None,
    }
}

#[test]
fn p1pr_tcp_proxy_first_k1_second_k2_third_k2_no_auth_mix_recent_label_match() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mock = start_mock(|req| match req.authorization.as_deref() {
        Some(a) if a == format!("Bearer {KEY_A}").as_str() => {
            MockReply::json(200, r#"{"servedBy":"A"}"#)
        }
        Some(a) if a == format!("Bearer {KEY_B}").as_str() => {
            MockReply::json(200, r#"{"servedBy":"B"}"#)
        }
        _ => MockReply::json(401, r#"{"error":"unexpected key"}"#),
    });
    let keys = vec![
        EntryKeyMeta {
            id: "default".to_string(),
            label: "主力 Key".to_string(),
            enabled: true,
            priority: 0,
        },
        EntryKeyMeta {
            id: "k2".to_string(),
            label: "月近 Key".to_string(),
            enabled: true,
            priority: 1,
        },
    ];
    let cfg = build_cfg(mock.addr, keys, Preset::Glm);
    assert!(halcyon_core::balance::resolve_query(&cfg.routes[0]).is_some());
    let mut initial = HashMap::new();
    initial.insert("pool".to_string(), KEY_A.to_string());
    let handle = server::start_with_secrets(cfg, None, initial).unwrap();
    let pool = KeyPoolState::shared();
    let mut ps = HashMap::new();
    ps.insert(
        ("pool".to_string(), "default".to_string()),
        KEY_A.to_string(),
    );
    ps.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    handle.configure_pool(pool.clone(), ps);

    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(dir.path()),
    );
    handle.configure_recent_key_usage(store.clone());

    let tid = uuid::Uuid::new_v4().to_string();
    assert_ne!(tid, "00000000-0000-0000-0000-000000000000");
    let body = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":tid,"input":"ping"});

    let (s1, _, b1) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s1, 200, "body={}", String::from_utf8_lossy(&b1));
    assert_eq!(
        mock.responses()
            .last()
            .and_then(|r| r.authorization.as_deref()),
        Some(format!("Bearer {KEY_A}").as_str())
    );
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("主力 Key"));
    assert!(
        pool.lock()
            .unwrap()
            .mapping_is_provisional("pool", &body, "m"),
        "无快照有查询入口首次选择须标 provisional"
    );

    let now = now_ms();
    {
        let mut p = pool.lock().unwrap();
        p.put_snapshot(
            "pool",
            "default",
            vec![p1pr_month_row(30, 900_000, now)],
            "ok".to_string(),
            Some(now),
            halcyon_core::balance::Provider::Glm,
            now,
        );
        p.put_snapshot(
            "pool",
            "k2",
            vec![p1pr_month_row(30, 300_000, now)],
            "ok".to_string(),
            Some(now),
            halcyon_core::balance::Provider::Glm,
            now,
        );
    }

    let (s2, _, b2) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s2, 200, "body={}", String::from_utf8_lossy(&b2));
    assert!(String::from_utf8_lossy(&b2).contains("\"servedBy\":\"B\""));
    assert_eq!(
        mock.responses()
            .last()
            .and_then(|r| r.authorization.as_deref()),
        Some(format!("Bearer {KEY_B}").as_str()),
        "第二次请求须改用 Key2 的 Authorization"
    );
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("月近 Key"));
    assert!(!pool
        .lock()
        .unwrap()
        .mapping_is_provisional("pool", &body, "m"));

    let (s3, _, _) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s3, 200);
    assert_eq!(
        mock.responses()
            .last()
            .and_then(|r| r.authorization.as_deref()),
        Some(format!("Bearer {KEY_B}").as_str())
    );
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("月近 Key"));

    let auths: Vec<String> = mock
        .responses()
        .iter()
        .filter_map(|r| r.authorization.clone())
        .collect();
    assert_eq!(
        auths,
        vec![
            format!("Bearer {KEY_A}"),
            format!("Bearer {KEY_B}"),
            format!("Bearer {KEY_B}")
        ],
        "三次上游 Authorization 顺序应为 A→B→B，绝不串号"
    );
    handle.shutdown();
    drop(store);
}

#[test]
fn p1pr_tcp_proxy_explicit_none_and_auto_unknown_not_provisional() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mock = start_mock(|_req| MockReply::json(200, r#"{"servedBy":"ok"}"#));

    let mut cfg_none = build_cfg(
        mock.addr,
        vec![kmeta("default", 0), kmeta("k2", 1)],
        Preset::Glm,
    );
    cfg_none.routes[0].balance.as_mut().unwrap().template = Some("none".to_string());
    assert!(halcyon_core::balance::resolve_query(&cfg_none.routes[0]).is_none());
    let h_none = server::start(cfg_none).unwrap();
    let p_none = KeyPoolState::shared();
    let mut ps = HashMap::new();
    ps.insert(
        ("pool".to_string(), "default".to_string()),
        KEY_A.to_string(),
    );
    ps.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    h_none.configure_pool(p_none.clone(), ps);
    let b1 = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":"explicit-none-sess","input":"ping"});
    let (s1, _, _) = http_post_proxy(h_none.addr(), &b1, &[]);
    assert_eq!(s1, 200);
    assert!(!p_none
        .lock()
        .unwrap()
        .mapping_is_provisional("pool", &b1, "m"));
    h_none.shutdown();

    let cfg_auto = build_cfg(
        mock.addr,
        vec![kmeta("default", 0), kmeta("k2", 1)],
        Preset::Generic,
    );
    assert!(halcyon_core::balance::resolve_query(&cfg_auto.routes[0]).is_none());
    let h_auto = server::start(cfg_auto).unwrap();
    let p_auto = KeyPoolState::shared();
    let mut ps2 = HashMap::new();
    ps2.insert(
        ("pool".to_string(), "default".to_string()),
        KEY_A.to_string(),
    );
    ps2.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    h_auto.configure_pool(p_auto.clone(), ps2);
    let b2 = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":"auto-unknown-sess","input":"ping"});
    let (s2, _, _) = http_post_proxy(h_auto.addr(), &b2, &[]);
    assert_eq!(s2, 200);
    assert!(!p_auto
        .lock()
        .unwrap()
        .mapping_is_provisional("pool", &b2, "m"));
    h_auto.shutdown();
}
#[test]
fn p12_tcp_same_session_5h_exhausted_key2_switches_direct_to_key1_no_extra_hit() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mock = start_mock(|req| match req.authorization.as_deref() {
        Some(a) if a == format!("Bearer {KEY_A}").as_str() => {
            MockReply::json(200, r#"{"servedBy":"key1"}"#)
        }
        Some(a) if a == format!("Bearer {KEY_B}").as_str() => {
            MockReply::json(200, r#"{"servedBy":"key2"}"#)
        }
        _ => MockReply::json(401, r#"{"error":"unexpected key"}"#),
    });
    let keys = vec![
        EntryKeyMeta {
            id: "default".to_string(),
            label: "一号 Key".to_string(),
            enabled: true,
            priority: 0,
        },
        EntryKeyMeta {
            id: "k2".to_string(),
            label: "二号 Key".to_string(),
            enabled: true,
            priority: 1,
        },
    ];
    let cfg = build_cfg(mock.addr, keys, Preset::Glm);
    assert!(halcyon_core::balance::resolve_query(&cfg.routes[0]).is_some());
    let mut initial = HashMap::new();
    initial.insert("pool".to_string(), KEY_A.to_string());
    let handle = server::start_with_secrets(cfg, None, initial).unwrap();
    let pool = KeyPoolState::shared();
    let mut ps = HashMap::new();
    ps.insert(
        ("pool".to_string(), "default".to_string()),
        KEY_A.to_string(),
    );
    ps.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    handle.configure_pool(pool.clone(), ps);

    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(dir.path()),
    );
    handle.configure_recent_key_usage(store.clone());

    let month_row = |pct: i64, reset_ms: i64| halcyon_core::balance::QuotaRow {
        label: "月总额度".to_string(),
        pct: Some(pct),
        reset: None,
        reset_at_ms: Some(reset_ms),
        window_secs: Some(2_592_000),
        detail: None,
    };
    let h5_row = |pct: i64, reset_ms: i64| halcyon_core::balance::QuotaRow {
        label: "5h 额度".to_string(),
        pct: Some(pct),
        reset: None,
        reset_at_ms: Some(reset_ms),
        window_secs: Some(18_000),
        detail: None,
    };

    // 初始快照使 k2 月 reset 更近：同一会话第一次走 Key2（KEY_B），建立正常普通粘性。
    let now = now_ms();
    {
        let mut p = pool.lock().unwrap();
        p.put_snapshot(
            "pool",
            "default",
            vec![month_row(20, now + 900_000), h5_row(10, now + 3_600_000)],
            "ok".to_string(),
            Some(now),
            halcyon_core::balance::Provider::Glm,
            now,
        );
        p.put_snapshot(
            "pool",
            "k2",
            vec![month_row(20, now + 200_000), h5_row(10, now + 3_600_000)],
            "ok".to_string(),
            Some(now),
            halcyon_core::balance::Provider::Glm,
            now,
        );
    }

    let tid = uuid::Uuid::new_v4().to_string();
    let body = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":tid,"input":"ping-1"});
    let (s1, _, b1) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s1, 200, "body={}", String::from_utf8_lossy(&b1));
    assert!(String::from_utf8_lossy(&b1).contains("key2"));
    assert_eq!(
        mock.responses()
            .last()
            .and_then(|r| r.authorization.as_deref()),
        Some(format!("Bearer {KEY_B}").as_str()),
        "第一次请求应走 Key2"
    );
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("二号 Key"));

    // 发布 Key2 5h=100% 且 reset 未来的快照（月窗口仍有余），Key1 保持健康。
    let now2 = now_ms();
    {
        let mut p = pool.lock().unwrap();
        p.put_snapshot(
            "pool",
            "k2",
            vec![month_row(20, now2 + 200_000), h5_row(100, now2 + 3_600_000)],
            "ok".to_string(),
            Some(now2),
            halcyon_core::balance::Provider::Glm,
            now2,
        );
        p.put_snapshot(
            "pool",
            "default",
            vec![month_row(20, now2 + 500_000), h5_row(10, now2 + 3_600_000)],
            "ok".to_string(),
            Some(now2),
            halcyon_core::balance::Provider::Glm,
            now2,
        );
    }

    // 同一会话第二次请求：直接选 Key1（KEY_A），Key2 不再被命中（不先打一次 Key2 再等 429）。
    let (s2, _, b2) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s2, 200, "body={}", String::from_utf8_lossy(&b2));
    assert!(String::from_utf8_lossy(&b2).contains("key1"));
    assert_eq!(
        mock.responses()
            .last()
            .and_then(|r| r.authorization.as_deref()),
        Some(format!("Bearer {KEY_A}").as_str()),
        "Key2 5h 已知耗尽后同会话下一次实际 Authorization 必须为 Key1"
    );
    assert_eq!(
        store.label_for(&tid, "pool").as_deref(),
        Some("一号 Key"),
        "recent label 须与实际使用的 Key1 一致"
    );

    // 第三次同会话请求仍走 Key1；Key2 全程只被命中第一次那 1 次。
    let (s3, _, _) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s3, 200);
    let auths: Vec<String> = mock
        .responses()
        .iter()
        .filter_map(|r| r.authorization.clone())
        .collect();
    assert_eq!(
        auths,
        vec![
            format!("Bearer {KEY_B}"),
            format!("Bearer {KEY_A}"),
            format!("Bearer {KEY_A}")
        ],
        "三次上游 Authorization 必须依次为 Key2 → Key1 → Key1，Key2 仅命中 1 次"
    );
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("一号 Key"));

    handle.shutdown();
    drop(store);
}
fn ds_build_cfg(upstream_addr: SocketAddr, keys: Vec<EntryKeyMeta>) -> ResolvedConfig {
    let mut entries = BTreeMap::new();
    entries.insert(
        "pool".to_string(),
        UpstreamEntry {
            display_name: "DeepSeekPool".to_string(),
            enabled: true,
            preset: Some(Preset::DeepSeek),
            upstream: format!("http://{upstream_addr}/v1"),
            models: vec![EntryModel {
                id: "deepseek-chat".to_string(),
                ..Default::default()
            }],
            keys: Some(keys),
            balance: Some(BalanceCfg {
                url: Some(format!("http://{upstream_addr}/user/balance")),
                template: Some("deepseek".to_string()),
                custom: None,
            }),
            ..Default::default()
        },
    );
    ResolvedConfig::try_from(Config {
        listen: "127.0.0.1:0".to_string(),
        entries,
        ..Default::default()
    })
    .unwrap()
}

fn ds_put_bal(
    pool: &halcyon_core::key_pool::SharedKeyPool,
    kid: &str,
    amount: f64,
    currency: &str,
    available: Option<bool>,
) {
    let now = now_ms();
    let mut p = pool.lock().unwrap();
    p.put_snapshot(
        "pool",
        kid,
        Vec::new(),
        "ok".to_string(),
        Some(now),
        halcyon_core::balance::Provider::DeepSeek,
        now,
    );
    p.set_snapshot_balance(
        "pool",
        kid,
        Some(halcyon_core::balance::BalanceInfo {
            amount,
            currency: currency.to_string(),
            available,
        }),
    );
}

fn ds_start_pool(
    cfg: ResolvedConfig,
    secrets: &[(&str, &str)],
) -> (server::ServerHandle, halcyon_core::key_pool::SharedKeyPool) {
    let handle = server::start_with_secrets(cfg, None, HashMap::new()).unwrap();
    let pool = KeyPoolState::shared();
    let mut ps = HashMap::new();
    for (kid, secret) in secrets {
        ps.insert(("pool".to_string(), kid.to_string()), secret.to_string());
    }
    handle.configure_pool(pool.clone(), ps);
    (handle, pool)
}

fn ds_model_auths(mock: &MockUpstream) -> Vec<String> {
    mock.requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/v1/responses")
        .filter_map(|r| r.authorization.clone())
        .collect()
}

#[test]
fn ds_balance_tcp_first_and_sticky_then_zero_switch_no_extra_hits_and_recent_label() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mock = start_mock(|req| match req.authorization.as_deref() {
        Some(a) if a == format!("Bearer {KEY_A}").as_str() => {
            MockReply::json(200, r#"{"servedBy":"A"}"#)
        }
        Some(a) if a == format!("Bearer {KEY_B}").as_str() => {
            MockReply::json(200, r#"{"servedBy":"B"}"#)
        }
        _ => MockReply::json(401, r#"{"error":"unexpected key"}"#),
    });
    let keys = vec![
        EntryKeyMeta {
            id: "default".to_string(),
            label: "一号 Key".to_string(),
            enabled: true,
            priority: 0,
        },
        EntryKeyMeta {
            id: "k2".to_string(),
            label: "二号 Key".to_string(),
            enabled: true,
            priority: 1,
        },
    ];
    let cfg = ds_build_cfg(mock.addr, keys);
    assert_eq!(
        halcyon_core::balance::route_provider(&cfg.routes[0]),
        halcyon_core::balance::Provider::DeepSeek
    );
    let (handle, pool) = ds_start_pool(cfg, &[("default", KEY_A), ("k2", KEY_B)]);

    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(dir.path()),
    );
    handle.configure_recent_key_usage(store.clone());

    ds_put_bal(&pool, "default", 50.0, "CNY", Some(true));
    ds_put_bal(&pool, "k2", 200.0, "CNY", Some(true));
    let tid = uuid::Uuid::new_v4().to_string();
    let body =
        serde_json::json!({"model":"hcy-pool/deepseek-chat","prompt_cache_key":tid,"input":"ping"});

    let (s1, _, b1) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s1, 200);
    assert!(String::from_utf8_lossy(&b1).contains(r#""servedBy":"B""#));
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("二号 Key"));

    let (s2, _, _) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s2, 200);
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("二号 Key"));

    // Key2 余额变 0：下一次同会话直接切 Key1，不再先打一次 Key2。
    ds_put_bal(&pool, "k2", 0.0, "CNY", Some(true));
    let (s3, _, b3) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s3, 200);
    assert!(String::from_utf8_lossy(&b3).contains(r#""servedBy":"A""#));
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("一号 Key"));

    let (s4, _, _) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s4, 200);
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("一号 Key"));

    assert_eq!(
        ds_model_auths(&mock),
        vec![
            format!("Bearer {KEY_B}"),
            format!("Bearer {KEY_B}"),
            format!("Bearer {KEY_A}"),
            format!("Bearer {KEY_A}"),
        ],
        "Authorization 顺序与命中次数精确匹配，Key2 归零后零多余命中"
    );
    assert_eq!(
        mock.balance_hits.load(Ordering::SeqCst),
        0,
        "路由不自行发余额查询"
    );
    handle.shutdown();
    drop(store);
}

#[test]
fn ds_balance_tcp_402_switches_once_commits_after_success_and_records_final_label() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mock = start_mock(|req| match req.authorization.as_deref() {
        Some(a) if a == format!("Bearer {KEY_A}").as_str() => MockReply::json(
            402,
            r#"{"error":{"message":"Insufficient Balance","type":"insufficient_balance","code":"invalid_request_error"}}"#,
        ),
        Some(a) if a == format!("Bearer {KEY_B}").as_str() => {
            MockReply::json(200, r#"{"servedBy":"B"}"#)
        }
        _ => MockReply::json(401, r#"{"error":"unexpected key"}"#),
    });
    let keys = vec![
        EntryKeyMeta {
            id: "k1".to_string(),
            label: "余额一号".to_string(),
            enabled: true,
            priority: 0,
        },
        EntryKeyMeta {
            id: "k2".to_string(),
            label: "余额二号".to_string(),
            enabled: true,
            priority: 1,
        },
    ];
    let cfg = ds_build_cfg(mock.addr, keys);
    let (handle, pool) = ds_start_pool(cfg, &[("k1", KEY_A), ("k2", KEY_B)]);

    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(dir.path()),
    );
    handle.configure_recent_key_usage(store.clone());

    // k1 余额更多先被选中，但上游明确 402 余额不足 → 切换一次到 k2 并 commit。
    ds_put_bal(&pool, "k1", 100.0, "CNY", Some(true));
    ds_put_bal(&pool, "k2", 80.0, "CNY", Some(true));
    let tid = uuid::Uuid::new_v4().to_string();
    let body =
        serde_json::json!({"model":"hcy-pool/deepseek-chat","prompt_cache_key":tid,"input":"ping"});

    let (s1, _, b1) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(
        s1,
        200,
        "402 应切换备用 Key，实际 body={}",
        String::from_utf8_lossy(&b1)
    );
    assert!(String::from_utf8_lossy(&b1).contains(r#""servedBy":"B""#));
    assert_eq!(
        ds_model_auths(&mock),
        vec![format!("Bearer {KEY_A}"), format!("Bearer {KEY_B}")],
        "首次 402 + 备用一次 = 精确 2 次上游请求"
    );
    assert_eq!(
        pool.lock()
            .unwrap()
            .current_mapping("pool", &body, "deepseek-chat")
            .as_deref(),
        Some("k2"),
        "备用成功后才 commit 新映射"
    );
    assert!(pool
        .lock()
        .unwrap()
        .key_has_active_cooldown("pool", "k1", now_ms()));
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("余额二号"));

    let (s2, _, _) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s2, 200);
    assert_eq!(
        ds_model_auths(&mock),
        vec![
            format!("Bearer {KEY_A}"),
            format!("Bearer {KEY_B}"),
            format!("Bearer {KEY_B}"),
        ],
        "切换成功后下次直接命中 k2，不再打 k1"
    );
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("余额二号"));

    handle.shutdown();
    drop(store);
}

#[test]
fn ds_balance_tcp_402_backup_fail_keeps_old_mapping_and_records_final_label() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mock = start_mock(|req| match req.authorization.as_deref() {
        Some(a) if a == format!("Bearer {KEY_A}").as_str() => {
            MockReply::json(402, r#"{"error":{"message":"Balance empty from A"}}"#)
        }
        Some(a) if a == format!("Bearer {KEY_B}").as_str() => {
            MockReply::json(402, r#"{"error":{"message":"Balance empty from B"}}"#)
        }
        _ => MockReply::json(401, "unknown key"),
    });
    let keys = vec![
        EntryKeyMeta {
            id: "k1".to_string(),
            label: "首选 Key".to_string(),
            enabled: true,
            priority: 0,
        },
        EntryKeyMeta {
            id: "k2".to_string(),
            label: "备用 Key".to_string(),
            enabled: true,
            priority: 1,
        },
    ];
    let cfg = ds_build_cfg(mock.addr, keys);
    let (handle, pool) = ds_start_pool(cfg, &[("k1", KEY_A), ("k2", KEY_B)]);
    ds_put_bal(&pool, "k1", 100.0, "CNY", Some(true));
    ds_put_bal(&pool, "k2", 50.0, "CNY", Some(true));

    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(dir.path()),
    );
    handle.configure_recent_key_usage(store.clone());

    let tid = uuid::Uuid::new_v4().to_string();
    let body =
        serde_json::json!({"model":"hcy-pool/deepseek-chat","prompt_cache_key":tid,"input":"x"});
    let (status, _, got) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(status, 402);
    assert!(
        String::from_utf8_lossy(&got).contains("from B"),
        "最多切换一次后回传备用响应：{}",
        String::from_utf8_lossy(&got)
    );
    assert_eq!(
        ds_model_auths(&mock),
        vec![format!("Bearer {KEY_A}"), format!("Bearer {KEY_B}")],
        "首次 + 最多一次切换 = 2 次上游调用，不二次重试"
    );
    assert_eq!(
        pool.lock()
            .unwrap()
            .current_mapping("pool", &body, "deepseek-chat")
            .as_deref(),
        Some("k1"),
        "备用未成功（非 <400）不 commit 映射到备用 Key"
    );
    // 本次上游最终响应由备用 k2 产生：recent label 记录实际最终响应的 Key label。
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("备用 Key"));

    handle.shutdown();
    drop(store);
}

#[test]
fn ds_balance_tcp_non_balance_errors_and_402_no_backup_and_non_ds_402() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mode: Arc<Mutex<(u16, String)>> = Arc::new(Mutex::new((
        400,
        r#"{"error":{"message":"bad"}}"#.to_string(),
    )));
    let mode_bg = mode.clone();
    let mock = start_mock(move |req| {
        let Some(auth) = req.authorization.as_deref() else {
            return MockReply::json(401, "no auth");
        };
        if auth == format!("Bearer {KEY_A}") {
            let m = mode_bg.lock().unwrap();
            let mut r = MockReply::json(m.0, &m.1);
            if m.0 == 402 {
                r.extra.push(("Retry-After".to_string(), "77".to_string()));
            }
            r
        } else {
            MockReply::json(200, r#"{"servedBy":"SHOULD_NOT_SWITCH"}"#)
        }
    });
    let keys = vec![
        EntryKeyMeta {
            id: "k1".to_string(),
            label: "首选 Key".to_string(),
            enabled: true,
            priority: 0,
        },
        EntryKeyMeta {
            id: "k2".to_string(),
            label: "备用 Key".to_string(),
            enabled: true,
            priority: 1,
        },
    ];
    // 故意不配置 k2 的 secret：备用始终不可选，便于精确验证 402 无备用与错误不切换。
    let cfg = ds_build_cfg(mock.addr, keys);
    let (handle, pool) = ds_start_pool(cfg, &[("k1", KEY_A)]);
    ds_put_bal(&pool, "k1", 100.0, "CNY", Some(true));

    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(dir.path()),
    );
    handle.configure_recent_key_usage(store.clone());

    let non_balance = [
        (
            400u16,
            r#"{"error":{"message":"Invalid request format"}}"#.to_string(),
        ),
        (
            401,
            r#"{"error":{"message":"Authentication Fails"}}"#.to_string(),
        ),
        (403, r#"{"error":{"message":"Forbidden"}}"#.to_string()),
        (
            429,
            r#"{"error":{"message":"Rate limit reached","type":"rate_limit_reached"}}"#.to_string(),
        ),
        (500, r#"{"error":{"message":"Server error"}}"#.to_string()),
    ];
    for (code, body_str) in &non_balance {
        *mode.lock().unwrap() = (*code, body_str.clone());
        let before = ds_model_auths(&mock).len();
        let tid = uuid::Uuid::new_v4().to_string();
        let req_body = serde_json::json!({"model":"hcy-pool/deepseek-chat","prompt_cache_key":tid,"input":"x"});
        let (st, _, got) = http_post_proxy(handle.addr(), &req_body, &[]);
        assert_eq!(st, *code, "非余额错误 {code} 原样返回状态");
        assert_eq!(String::from_utf8_lossy(&got), body_str.as_str());
        let after = ds_model_auths(&mock);
        assert_eq!(
            after.len() - before,
            1,
            "非余额错误绝不切换（只 1 次上游调用）"
        );
        assert_eq!(
            after.last().map(String::as_str),
            Some(format!("Bearer {KEY_A}").as_str())
        );
        assert!(!pool
            .lock()
            .unwrap()
            .key_has_active_cooldown("pool", "k1", now_ms()));
        assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("首选 Key"));
    }

    // 402 明确余额不足但无备用：原样回传原始 402、Retry-After 与正文，不记多余上游调用。
    *mode.lock().unwrap() = (
        402,
        r#"{"error":{"message":"Insufficient Balance ORIGINAL"}}"#.to_string(),
    );
    // 无可用备用时原样保留 402 正文与 Retry-After 恢复头。
    let before = ds_model_auths(&mock).len();
    let tid402 = uuid::Uuid::new_v4().to_string();
    let req402 =
        serde_json::json!({"model":"hcy-pool/deepseek-chat","prompt_cache_key":tid402,"input":"x"});
    let (st402, head402, got402) = http_post_proxy(handle.addr(), &req402, &[]);
    assert_eq!(st402, 402);
    assert!(String::from_utf8_lossy(&got402).contains("ORIGINAL"));
    assert!(head402.to_ascii_lowercase().contains("retry-after: 77"));
    assert_eq!(
        ds_model_auths(&mock).len() - before,
        1,
        "无可用备用不反复尝试"
    );

    handle.shutdown();
    drop(store);

    // 对照：非 DeepSeek（Kimi Plan）收到 402 Insufficient Balance 不切换。
    let mock_k = start_mock(|req| {
        if req.authorization.as_deref() == Some(format!("Bearer {KEY_A}").as_str()) {
            MockReply::json(402, r#"{"error":{"message":"Insufficient Balance"}}"#)
        } else {
            MockReply::json(200, r#"{"servedBy":"SHOULD_NOT_SWITCH"}"#)
        }
    });
    let mut entries = BTreeMap::new();
    entries.insert(
        "pool".to_string(),
        UpstreamEntry {
            display_name: "KimiPool".to_string(),
            enabled: true,
            preset: Some(Preset::Kimi),
            upstream: format!("http://{}/v1", mock_k.addr),
            models: vec![EntryModel {
                id: "m".to_string(),
                ..Default::default()
            }],
            keys: Some(vec![kmeta("k1", 0), kmeta("k2", 1)]),
            balance: Some(BalanceCfg {
                url: Some(format!("http://{}/usages", mock_k.addr)),
                template: Some("kimi".to_string()),
                custom: None,
            }),
            ..Default::default()
        },
    );
    let cfg_k = ResolvedConfig::try_from(Config {
        listen: "127.0.0.1:0".to_string(),
        entries,
        ..Default::default()
    })
    .unwrap();
    let (hk, pk) = ds_start_pool(cfg_k, &[("k1", KEY_A), ("k2", KEY_B)]);
    let body_k = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":"plan-402-session"});
    let (sk, _, bk) = http_post_proxy(hk.addr(), &body_k, &[]);
    assert_eq!(
        sk,
        402,
        "Kimi 套餐路由不因 402 触发切换：{}",
        String::from_utf8_lossy(&bk)
    );
    assert_eq!(ds_model_auths(&mock_k).len(), 1, "Kimi 402 只调用 1 次上游");
    assert!(!pk
        .lock()
        .unwrap()
        .key_has_active_cooldown("pool", "k1", now_ms()));
    hk.shutdown();
}
#[test]
fn reset_requal_tcp_429_takeover_keeps_key1_after_reset_then_key2_when_key1_fails() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fail_b = Arc::new(AtomicBool::new(true));
    let fail_b_bg = fail_b.clone();
    let mock = start_mock(move |req| match req.authorization.as_deref() {
        Some(a) if a == format!("Bearer {KEY_A}").as_str() => {
            MockReply::json(200, r#"{"servedBy":"key1"}"#)
        }
        Some(a) if a == format!("Bearer {KEY_B}").as_str() => {
            if fail_b_bg.load(Ordering::SeqCst) {
                MockReply::json(429, &quota_429_body("5h usage limit reached"))
            } else {
                MockReply::json(200, r#"{"servedBy":"key2"}"#)
            }
        }
        _ => MockReply::json(401, r#"{"error":"unexpected key"}"#),
    });
    let keys = vec![
        EntryKeyMeta {
            id: "k1".to_string(),
            label: "一号 Key".to_string(),
            enabled: true,
            priority: 0,
        },
        EntryKeyMeta {
            id: "k2".to_string(),
            label: "二号 Key".to_string(),
            enabled: true,
            priority: 1,
        },
    ];
    let cfg = build_cfg(mock.addr, keys, Preset::Glm);
    let handle = server::start_with_secrets(cfg, None, HashMap::new()).unwrap();
    let pool = KeyPoolState::shared();
    let mut ps = HashMap::new();
    ps.insert(("pool".to_string(), "k1".to_string()), KEY_A.to_string());
    ps.insert(("pool".to_string(), "k2".to_string()), KEY_B.to_string());
    handle.configure_pool(pool.clone(), ps);

    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(dir.path()),
    );
    handle.configure_recent_key_usage(store.clone());

    let h5_row = |pct: i64, reset_ms: i64| halcyon_core::balance::QuotaRow {
        label: "5h 额度".to_string(),
        pct: Some(pct),
        reset: None,
        reset_at_ms: Some(reset_ms),
        window_secs: Some(18_000),
        detail: None,
    };
    let t0 = now_ms();
    let reset_at = t0 + 180;
    {
        let mut p = pool.lock().unwrap();
        p.put_snapshot(
            "pool",
            "k1",
            vec![h5_row(10, t0 + 3_600_000)],
            "ok".into(),
            Some(t0),
            halcyon_core::balance::Provider::Glm,
            t0,
        );
        // k2 5h reset 更近 -> 首次新会话先选 k2。
        p.put_snapshot(
            "pool",
            "k2",
            vec![h5_row(10, reset_at)],
            "ok".into(),
            Some(t0),
            halcyon_core::balance::Provider::Glm,
            t0,
        );
    }

    let tid = uuid::Uuid::new_v4().to_string();
    let body = serde_json::json!({"model":"hcy-pool/m","prompt_cache_key":tid,"input":"ping"});

    // 第一次请求：先打 k2 收到 5h 配额 429，代理在发出客户端字节前切到 k1 成功返回 200（任务无感）。
    let (s1, _, b1) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s1, 200, "body={}", String::from_utf8_lossy(&b1));
    assert!(String::from_utf8_lossy(&b1).contains("key1"));
    let auths1: Vec<String> = mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/v1/responses")
        .filter_map(|r| r.authorization.clone())
        .collect();
    assert_eq!(
        auths1,
        vec![format!("Bearer {KEY_B}"), format!("Bearer {KEY_A}")],
        "首次先打 Key2 配额 429 再切 Key1，客户端拿到 200"
    );
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("一号 Key"));
    assert_eq!(
        pool.lock()
            .unwrap()
            .current_mapping("pool", &body, "m")
            .as_deref(),
        Some("k1")
    );

    // 等待越过已知 resetAt（纯本地短等待，有上限保护）。
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while now_ms() < reset_at + 30 {
        assert!(std::time::Instant::now() < deadline, "等待 reset 超时");
        std::thread::sleep(Duration::from_millis(5));
    }
    // mock 中 Key2 仍然配置为“若被调用就返回 429”，因此 reset 后若误打 Key2 会立刻暴露。
    assert!(
        !pool
            .lock()
            .unwrap()
            .key_has_active_cooldown("pool", "k2", now_ms()),
        "reset 到期后 k2 定时冷却已解除（候选资格恢复）"
    );

    // reset 后同会话连续两请求：直接走健康 Key1，不强制回切 Key2、无多余 Key2 上游命中。
    let (s2, _, b2) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(
        s2,
        200,
        "Key2 若被误打会返回 429，实际 body={}",
        String::from_utf8_lossy(&b2)
    );
    assert!(String::from_utf8_lossy(&b2).contains("key1"));
    let (s3, _, b3) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(s3, 200);
    assert!(String::from_utf8_lossy(&b3).contains("key1"));
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("一号 Key"));

    // 当前 Key1 失效（写 5h 耗尽快照，reset 在未来）后：下一请求立即选到已恢复的 Key2。
    fail_b.store(false, Ordering::SeqCst);
    let tn = now_ms();
    pool.lock().unwrap().put_snapshot(
        "pool",
        "k1",
        vec![h5_row(100, tn + 3_600_000)],
        "ok".into(),
        Some(tn),
        halcyon_core::balance::Provider::Glm,
        tn,
    );
    let (s4, _, b4) = http_post_proxy(handle.addr(), &body, &[]);
    assert_eq!(
        s4,
        200,
        "Key1 失效后应切到已恢复 Key2，body={}",
        String::from_utf8_lossy(&b4)
    );
    assert!(String::from_utf8_lossy(&b4).contains("key2"));
    assert_eq!(store.label_for(&tid, "pool").as_deref(), Some("二号 Key"));

    let all_auths: Vec<String> = mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == "/v1/responses")
        .filter_map(|r| r.authorization.clone())
        .collect();
    assert_eq!(
        all_auths,
        vec![
            format!("Bearer {KEY_B}"),
            format!("Bearer {KEY_A}"),
            format!("Bearer {KEY_A}"),
            format!("Bearer {KEY_A}"),
            format!("Bearer {KEY_B}"),
        ],
        "完整链路 Key2(429)→Key1→Key1(reset后)→Key1→Key2(Key1失效后)，Key2 零多余命中"
    );

    handle.shutdown();
    drop(store);
}
