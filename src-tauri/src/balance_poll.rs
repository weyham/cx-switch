//! 余额/额度轮询：每 5 分钟一次 + 收到刷新信号立即一次。
//! 仅使用 `SecretsStore` 受控托管的 API Key（不再回退内存 KeyRing）；
//! 结果（结构化档位行 + 原始响应文本）供用量面板展示，不进托盘菜单。

use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};

use halcyon_core::balance;

use crate::{RouteBalance, ShimState};

pub const POLL_INTERVAL: Duration = Duration::from_secs(300);

/// 启动轮询线程；返回手动刷新信号的发送端（面板"刷新"按钮触发）。
pub fn spawn(app: AppHandle) -> Sender<()> {
    let (tx, rx) = channel::<()>();
    std::thread::spawn(move || poll_loop(app, rx));
    tx
}

fn poll_loop(app: AppHandle, rx: Receiver<()>) {
    loop {
        poll_once(&app);
        let _ = rx.recv_timeout(POLL_INTERVAL);
    }
}

/// 查单个入口的余额/额度并写入缓存，同时推送 `balance-updated` 事件。
/// 若入口不存在或未启用，返回 `None`。
pub fn poll_entry(app: &AppHandle, entry_key: &str) -> Option<RouteBalance> {
    let state = app.state::<ShimState>();
    let route = state
        .routes
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.name == entry_key && r.enabled)
        .cloned()?;
    let result = match balance::resolve_query(&route) {
        None => RouteBalance {
            rows: Vec::new(),
            status: "未配置用量查询".to_string(),
            raw: None,
            fetched_at_ms: None,
        },
        Some(query) => {
            let auth = state
                .secrets
                .lock()
                .unwrap()
                .get_plaintext(&route.name)
                .ok()
                .flatten()
                .filter(|k| !k.trim().is_empty())
                .map(|k| format!("Bearer {k}"));
            match auth {
                None => RouteBalance {
                    rows: Vec::new(),
                    status: "未配置 API Key".to_string(),
                    raw: None,
                    fetched_at_ms: None,
                },
                Some(auth) => match balance::fetch_json(&query.url, &auth) {
                    Ok(body) => {
                        let raw = serde_json::to_string_pretty(&body).ok();
                        match balance::parse_custom(&query.spec, &body) {
                            Ok(rows) => RouteBalance {
                                rows,
                                status: "ok".to_string(),
                                raw,
                                fetched_at_ms: Some(now_ms()),
                            },
                            Err(e) => RouteBalance {
                                rows: Vec::new(),
                                status: format!("解析失败：{e}"),
                                raw,
                                fetched_at_ms: None,
                            },
                        }
                    }
                    Err(e) => RouteBalance {
                        rows: Vec::new(),
                        status: format!("查询失败：{e}"),
                        raw: None,
                        fetched_at_ms: None,
                    },
                },
            }
        }
    };
    state
        .balance_rows
        .lock()
        .unwrap()
        .insert(route.name.clone(), result.clone());
    let _ = app.emit(
        "balance-updated",
        serde_json::json!({ "entry_key": route.name }),
    );
    Some(result)
}

/// 使用受控托管 API Key 查一轮所有已启用入口的余额/额度。
fn poll_once(app: &AppHandle) {
    let routes = app.state::<ShimState>().routes.lock().unwrap().clone();
    for route in routes.iter().filter(|r| r.enabled) {
        let _ = poll_entry(app, &route.name);
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
