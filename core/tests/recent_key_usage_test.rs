//! 任务最近使用 Key 备注名代理端到端测试：本地 mock 上游 + 真实代理 TCP 客户端。
//! 全部使用合成 UUID、临时目录与合成密钥，不访问真实上游或真实 Codex 数据。

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use halcyon_core::config::{
    Config, EntryKeyMeta, EntryModel, Preset, ResolvedConfig, UpstreamEntry,
};
use halcyon_core::key_pool::KeyPoolState;
use halcyon_core::recent_key_usage::{RecentKeyUsageStore, DEFAULT_FILE_NAME};
use halcyon_core::server::{self, ServerHandle};
use serde_json::{json, Value};

static SERIAL: Mutex<()> = Mutex::new(());

const KEY_A: &str = "sk-test-key-a-1111111111";
const KEY_B: &str = "sk-test-key-b-2222222222";

const T1: &str = "aaaaaaaa-1111-4111-8111-111111111111";
const T2: &str = "bbbbbbbb-2222-4222-8222-222222222222";
const T3: &str = "cccccccc-3333-4333-8333-333333333333";
const T4: &str = "dddddddd-4444-4444-8444-444444444444";

struct MockHandle {
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl Drop for MockHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn start_mock<F>(handler: F) -> (SocketAddr, MockHandle)
where
    F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let handler = Arc::new(handler);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();

    let join = thread::spawn(move || {
        while !stop_bg.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let h = handler.clone();
                    thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(match stream.try_clone() {
                            Ok(s) => s,
                            Err(_) => return,
                        });
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut content_len = 0usize;
                        let mut authorization = String::new();
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                let lk = k.trim().to_ascii_lowercase();
                                if lk == "content-length" {
                                    content_len = v.trim().parse().unwrap_or(0);
                                } else if lk == "authorization" {
                                    authorization = v.trim().to_string();
                                }
                            }
                        }
                        let mut body = vec![0u8; content_len];
                        if reader.read_exact(&mut body).is_err() {
                            return;
                        }
                        let (status, body_text) =
                            h(&authorization, &String::from_utf8_lossy(&body));
                        let reason = match status {
                            200 => "OK",
                            401 => "Unauthorized",
                            429 => "Too Many Requests",
                            _ => "Status",
                        };
                        let head = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body_text.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(body_text.as_bytes());
                        let _ = stream.flush();
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (
        addr,
        MockHandle {
            stop,
            join: Some(join),
        },
    )
}

fn kmeta(id: &str, label: &str, priority: i64) -> EntryKeyMeta {
    EntryKeyMeta {
        id: id.to_string(),
        label: label.to_string(),
        enabled: true,
        priority,
    }
}

fn route_entry(addr: SocketAddr, model: &str, keys: Option<Vec<EntryKeyMeta>>) -> UpstreamEntry {
    UpstreamEntry {
        display_name: model.to_string(),
        enabled: true,
        preset: Some(Preset::Generic),
        upstream: format!("http://{addr}/v1"),
        models: vec![EntryModel {
            id: model.to_string(),
            ..Default::default()
        }],
        keys,
        ..Default::default()
    }
}

fn build_multi_route_cfg(entries: Vec<(&str, UpstreamEntry)>) -> ResolvedConfig {
    let mut map = BTreeMap::new();
    for (name, entry) in entries {
        map.insert(name.to_string(), entry);
    }
    ResolvedConfig::try_from(Config {
        listen: "127.0.0.1:0".to_string(),
        entries: map,
        ..Default::default()
    })
    .unwrap()
}

fn post_responses(proxy_addr: SocketAddr, body: &Value) -> (u16, String) {
    let raw = serde_json::to_string(body).unwrap();
    let mut stream = TcpStream::connect(proxy_addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let head = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        raw.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(raw.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut raw_resp = Vec::new();
    stream.read_to_end(&mut raw_resp).unwrap();
    let text = String::from_utf8_lossy(&raw_resp).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

struct RunningProxy(Option<ServerHandle>);

impl RunningProxy {
    fn handle(&self) -> &ServerHandle {
        self.0.as_ref().unwrap()
    }
}

impl Drop for RunningProxy {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.shutdown();
        }
    }
}

fn configure_pool_for(proxy: &ServerHandle, pairs: &[(&str, &str, &str)]) {
    let mut pool_secrets = HashMap::new();
    for (entry, kid, secret) in pairs {
        pool_secrets.insert((entry.to_string(), kid.to_string()), secret.to_string());
    }
    proxy.configure_pool(KeyPoolState::shared(), pool_secrets);
}

#[test]
fn pool_quota_switch_records_only_final_backup_label_and_persists() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (addr, _mock) = start_mock(|auth, _body| {
        if auth == format!("Bearer {KEY_A}") {
            (
                429,
                json!({"error": {"type": "insufficient_quota", "code": "insufficient_quota", "message": "quota exhausted"}}).to_string(),
            )
        } else if auth == format!("Bearer {KEY_B}") {
            (200, r#"{"servedBy":"B"}"#.to_string())
        } else {
            (401, r#"{"error":"unexpected key"}"#.to_string())
        }
    });
    let keys = vec![kmeta("k1", "主 Key", 0), kmeta("k2", "备用 Key", 1)];
    let cfg = build_multi_route_cfg(vec![("pool", route_entry(addr, "m", Some(keys)))]);
    let proxy = RunningProxy(Some(server::start(cfg).unwrap()));
    configure_pool_for(
        proxy.handle(),
        &[("pool", "k1", KEY_A), ("pool", "k2", KEY_B)],
    );

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(RecentKeyUsageStore::for_data_dir(dir.path()));
    proxy.handle().configure_recent_key_usage(store.clone());

    // 第一次：k1 配额失败切到 k2 成功，只记录最终成功的 k2 label。
    let (status, body) = post_responses(
        proxy.handle().addr(),
        &json!({"model": "hcy-pool/m", "prompt_cache_key": T1, "input": "ping"}),
    );
    assert_eq!(status, 200, "备用 Key 应成功: {body}");
    assert_eq!(
        store.label_for(T1, "pool").as_deref(),
        Some("备用 Key"),
        "内存查询应立即返回最终成功 Key 的 label，不受去抖写盘影响"
    );
    assert_eq!(store.label_for_task(T1).as_deref(), Some("备用 Key"));

    // 非 UUID 稳定字段不归因到任何任务（也不写入存储文件）。
    let (status2, _) = post_responses(
        proxy.handle().addr(),
        &json!({"model": "hcy-pool/m", "prompt_cache_key": "sess-not-uuid-999", "input": "ping"}),
    );
    assert_eq!(status2, 200);
    assert_eq!(store.label_for_task("sess-not-uuid-999"), None);

    store.flush();
    let file_path = dir.path().join(DEFAULT_FILE_NAME);
    let raw = std::fs::read_to_string(&file_path).unwrap();
    assert!(
        !raw.contains(KEY_A) && !raw.contains(KEY_B),
        "文件绝不包含 API Key 明文"
    );
    assert!(
        !raw.contains("sess-not-uuid-999"),
        "非 UUID 稳定字段不得持久化"
    );
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    let obj = parsed.as_object().unwrap();
    assert_eq!(obj.len(), 1, "文件中只应有已严格归属的任务记录: {raw}");
    assert!(obj.contains_key(T1));

    // 重开存储实例验证重启后可读。
    let reopened = RecentKeyUsageStore::for_data_dir(dir.path());
    assert_eq!(reopened.label_for(T1, "pool").as_deref(), Some("备用 Key"));
    assert_eq!(reopened.label_for_task(T1).as_deref(), Some("备用 Key"));
}

#[test]
fn pool_no_backup_and_non_quota_429_and_connect_failure_follow_final_response_rule() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (quota_addr, _m1) = start_mock(|_auth, _body| {
        (
            429,
            json!({"error": {"type": "insufficient_quota", "code": "insufficient_quota", "message": "quota exhausted"}}).to_string(),
        )
    });
    let (rpm_addr, _m2) = start_mock(|_auth, _body| {
        (
            429,
            json!({"error": {"type": "rate_limit_error", "code": "rate_limit_exceeded", "message": "too many requests"}}).to_string(),
        )
    });
    // 找一个立即拒绝连接的本地端口模拟连接失败。
    let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let cfg = build_multi_route_cfg(vec![
        (
            "onlya",
            route_entry(quota_addr, "m1", Some(vec![kmeta("k1", "唯一 Key", 0)])),
        ),
        (
            "rpm",
            route_entry(rpm_addr, "m2", Some(vec![kmeta("k1", "限流 Key", 0)])),
        ),
        (
            "down",
            route_entry(closed_addr, "m3", Some(vec![kmeta("k1", "断连 Key", 0)])),
        ),
    ]);
    let proxy = RunningProxy(Some(server::start(cfg).unwrap()));
    configure_pool_for(
        proxy.handle(),
        &[
            ("onlya", "k1", KEY_A),
            ("rpm", "k1", KEY_A),
            ("down", "k1", KEY_A),
        ],
    );

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(RecentKeyUsageStore::for_data_dir(dir.path()));
    proxy.handle().configure_recent_key_usage(store.clone());

    // 无备用可用：原始配额错误回传客户端，该请求实际最终由 k1 产生上游响应 → 记录 k1。
    let (s1, _) = post_responses(
        proxy.handle().addr(),
        &json!({"model": "hcy-onlya/m1", "prompt_cache_key": T2, "input": "x"}),
    );
    assert_eq!(s1, 429);
    assert_eq!(store.label_for(T2, "onlya").as_deref(), Some("唯一 Key"));

    // 非配额 429：不切换 Key，最终由 k1 响应 → 记录 k1 label。
    let (s2, _) = post_responses(
        proxy.handle().addr(),
        &json!({"model": "hcy-rpm/m2", "prompt_cache_key": T4, "input": "x"}),
    );
    assert_eq!(s2, 429);
    assert_eq!(store.label_for(T4, "rpm").as_deref(), Some("限流 Key"));

    // 连接失败（未拿到上游响应）：绝不记录。
    let (s3, _) = post_responses(
        proxy.handle().addr(),
        &json!({"model": "hcy-down/m3", "prompt_cache_key": T3, "input": "x"}),
    );
    assert_eq!(s3, 502, "上游不可达应回 502: {s3}");
    assert_eq!(store.label_for_task(T3), None);

    store.flush();
    let raw = std::fs::read_to_string(dir.path().join(DEFAULT_FILE_NAME)).unwrap();
    assert!(
        !raw.contains(T3),
        "连接失败任务的 UUID 不得出现在持久化文件中"
    );
    assert!(raw.contains(T2) && raw.contains(T4));
}

#[test]
fn single_default_key_records_label_via_conversation_id() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (addr, _mock) = start_mock(|auth, _body| {
        if auth == format!("Bearer {KEY_A}") {
            (200, r#"{"ok":true}"#.to_string())
        } else {
            (401, r#"{"error":"bad key"}"#.to_string())
        }
    });
    // keys 未配置 → 旧单密钥路径（route.keys_explicit == false）。
    let cfg = build_multi_route_cfg(vec![("solo", route_entry(addr, "m", None))]);
    let proxy = RunningProxy(Some(
        server::start_with_secrets(
            cfg,
            None,
            HashMap::from([("solo".to_string(), KEY_A.to_string())]),
        )
        .unwrap(),
    ));
    configure_pool_for(proxy.handle(), &[("solo", "default", KEY_A)]);

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(RecentKeyUsageStore::for_data_dir(dir.path()));
    proxy.handle().configure_recent_key_usage(store.clone());

    let (status, body) = post_responses(
        proxy.handle().addr(),
        &json!({"model": "hcy-solo/m", "conversation_id": T1, "input": "hello"}),
    );
    assert_eq!(status, 200, "单 Key 入口应正常返回: {body}");
    assert_eq!(
        store.label_for(T1, "solo").as_deref(),
        Some("默认 Key"),
        "单 default Key 记录其 label（默认 Key）"
    );

    // 停用/删除入口 Key 后，不触发新请求时历史 label 保持原记录；无使用任务仍 None。
    proxy.handle().set_entry_key_secret("solo", "default", None);
    store.flush();
    let reopened = RecentKeyUsageStore::for_data_dir(dir.path());
    assert_eq!(reopened.label_for(T1, "solo").as_deref(), Some("默认 Key"));
    assert_eq!(reopened.label_for_task(T2), None);
}
