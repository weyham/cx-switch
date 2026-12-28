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

fn query_one_key_with_fetch(
    query: Option<&balance::ResolvedQuery>,
    secret: Option<String>,
    fetch: &dyn Fn(&str, &str) -> Result<serde_json::Value, String>,
) -> RouteBalance {
    let Some(query) = query else {
        return RouteBalance {
            rows: Vec::new(),
            status: "未配置用量查询".to_string(),
            raw: None,
            fetched_at_ms: None,
        };
    };
    let auth = secret
        .filter(|k| !k.trim().is_empty())
        .map(|k| format!("Bearer {k}"));
    match auth {
        None => RouteBalance {
            rows: Vec::new(),
            status: "未配置 API Key".to_string(),
            raw: None,
            fetched_at_ms: None,
        },
        Some(auth) => match fetch(&query.url, &auth) {
            Ok(body) => {
                let raw = serde_json::to_string_pretty(&body).ok();
                match balance::parse_resolved(query, &body) {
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

/// 查单个入口下全部启用 Key 的余额/额度并写入共享快照缓存，同时更新旧 `balance_rows`。
/// 若入口不存在或未启用，返回 `None`。UI 与代理路由共读同一缓存快照。
pub fn poll_entry(app: &AppHandle, entry_key: &str) -> Option<RouteBalance> {
    let state = app.state::<ShimState>();
    let route = state
        .routes
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.name == entry_key && r.enabled)
        .cloned()?;
    let result = poll_route_snapshot(&route, &state.secrets, &state.key_pool, &|url, auth| {
        balance::fetch_json(url, auth)
    });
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

/// 轮询核心（可注入 mock 取数函数测试，不依赖 Tauri AppHandle）：
/// 轮询入口下所有启用 Key 写共享快照，并返回供旧 `balance_rows` 使用的单入口结果。
pub(crate) fn poll_route_snapshot(
    route: &halcyon_core::config::Route,
    secrets: &std::sync::Mutex<halcyon_core::secrets::SecretsStore>,
    key_pool: &halcyon_core::key_pool::SharedKeyPool,
    fetch: &dyn Fn(&str, &str) -> Result<serde_json::Value, String>,
) -> RouteBalance {
    let query = balance::resolve_query(route);
    let provider = balance::route_provider(route);
    let keys_meta = halcyon_core::key_pool::effective_keys_for_route(route);
    let mut per_key: Vec<(halcyon_core::config::EntryKeyMeta, RouteBalance)> = Vec::new();
    for km in keys_meta.iter().filter(|km| km.enabled) {
        let secret = secrets
            .lock()
            .unwrap()
            .get_plaintext_for_key(&route.name, &km.id)
            .ok()
            .flatten();
        let res = query_one_key_with_fetch(query.as_ref(), secret, fetch);
        let observed = res.fetched_at_ms.unwrap_or_else(now_ms);
        key_pool.lock().unwrap().put_snapshot(
            &route.name,
            &km.id,
            res.rows.clone(),
            res.status.clone(),
            res.fetched_at_ms,
            provider,
            observed,
        );
        per_key.push((km.clone(), res));
    }

    if route.keys.is_empty() {
        per_key
            .into_iter()
            .next()
            .map(|(_, r)| r)
            .unwrap_or(RouteBalance {
                rows: Vec::new(),
                status: "未配置 API Key".to_string(),
                raw: None,
                fetched_at_ms: None,
            })
    } else {
        let chosen = per_key
            .iter()
            .find(|(km, _)| km.id == "default")
            .or_else(|| per_key.first());
        match chosen {
            Some((_, r)) => r.clone(),
            None => RouteBalance {
                rows: Vec::new(),
                status: "无启用 Key".to_string(),
                raw: None,
                fetched_at_ms: None,
            },
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use halcyon_core::config::{
        BalanceCfg, Config, EntryKeyMeta, EntryModel, Preset, UpstreamEntry,
    };
    use std::sync::{Arc, Mutex};

    struct TmpDir(std::path::PathBuf);
    impl TmpDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("cxs-bpoll-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_route(keys: Vec<EntryKeyMeta>) -> halcyon_core::config::Route {
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            "k1".to_string(),
            UpstreamEntry {
                upstream: "https://open.bigmodel.cn/api/paas/v4".to_string(),
                preset: Some(Preset::Glm),
                models: vec![EntryModel {
                    id: "glm-x".to_string(),
                    ..Default::default()
                }],
                keys: if keys.is_empty() { None } else { Some(keys) },
                balance: Some(BalanceCfg {
                    url: Some("https://open.bigmodel.cn/api/monitor/usage/quota/limit".to_string()),
                    template: Some("glm".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let resolved = halcyon_core::config::ResolvedConfig::try_from(Config {
            entries,
            ..Default::default()
        })
        .unwrap();
        resolved.routes.into_iter().next().unwrap()
    }

    #[test]
    fn poll_full_pool_updates_shared_snapshot_and_single_key_legacy_unchanged() {
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        store
            .set_for_key("k1", "default", "sk-pool-default-1111")
            .unwrap();
        store
            .set_for_key("k1", "k2", "sk-pool-second-2222")
            .unwrap();
        store
            .set_for_key("k1", "k3", "sk-pool-disabled-3333")
            .unwrap();
        let secrets = Mutex::new(store);

        let keys = vec![
            EntryKeyMeta {
                id: "default".to_string(),
                label: "默认".to_string(),
                enabled: true,
                priority: 0,
            },
            EntryKeyMeta {
                id: "k2".to_string(),
                label: "第二".to_string(),
                enabled: true,
                priority: 1,
            },
            EntryKeyMeta {
                id: "k3".to_string(),
                label: "停用".to_string(),
                enabled: false,
                priority: 2,
            },
        ];
        let route = make_route(keys);
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_bg = calls.clone();
        let fetch = move |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
            calls_bg.lock().unwrap().push(auth.to_string());
            // default Key 5h 已耗尽(100%)，第二把 Key 5h 剩 90%。
            let p_default = auth.contains("sk-pool-default-1111");
            let pct = if p_default { 100 } else { 10 };
            Ok(serde_json::json!({
                "data": { "limits": [
                    { "unit": 3, "type": "TOKENS_LIMIT", "percentage": pct, "nextResetTime": 4_000_000_000_000i64 },
                    { "unit": 6, "type": "TOKENS_LIMIT", "percentage": 20, "nextResetTime": 4_000_000_000_000i64 }
                ] }
            }))
        };

        let top = poll_route_snapshot(&route, &secrets, &pool, &fetch);
        {
            let c = calls.lock().unwrap();
            assert_eq!(c.len(), 2, "只轮询启用 Key（停用 Key 不轮询）");
            assert!(c.iter().any(|a| a == "Bearer sk-pool-default-1111"));
            assert!(c.iter().any(|a| a == "Bearer sk-pool-second-2222"));
            assert!(!c.iter().any(|a| a.contains("disabled")));
        }
        // 多 Key 顶层旧 rows 取 default Key 的 rows（default 的 5h 为 100%）。
        assert_eq!(top.status, "ok");
        assert_eq!(top.rows[0].pct, Some(100));

        // 路由直接读共享快照：default 的 5h 耗尽被排除，选中 k2。
        let configured: std::collections::HashSet<String> =
            ["default".to_string(), "k2".to_string()]
                .into_iter()
                .collect();
        let chosen = pool
            .lock()
            .unwrap()
            .select_key(&halcyon_core::key_pool::SelectParams {
                entry_key: "k1",
                real_model: "glm-x",
                provider: halcyon_core::balance::Provider::Glm,
                keys_meta: &route.keys,
                configured_key_ids: &configured,
                body: &serde_json::json!({}),
                now_ms: now_ms(),
            });
        assert_eq!(
            chosen.as_deref(),
            Some("k2"),
            "路由应直接读到轮询写入的共享快照"
        );

        // 手动刷新/下一轮再次轮询全部启用 Key（每轮 +2 次调用）。
        poll_route_snapshot(&route, &secrets, &pool, &fetch);
        assert_eq!(calls.lock().unwrap().len(), 4);

        // 单 Key 无 keys 旧入口：只查 1 次，旧 rows 与快照完全一致。
        let single_route = make_route(Vec::new());
        calls.lock().unwrap().clear();
        let single_top = poll_route_snapshot(&single_route, &secrets, &pool, &fetch);
        assert_eq!(calls.lock().unwrap().len(), 1);
        let pool_snaps = pool.lock().unwrap().route_snapshots("k1");
        let def_snap = pool_snaps.get("default").unwrap();
        assert_eq!(single_top.rows, def_snap.rows);
        assert_eq!(single_top.status, def_snap.status);
        assert_eq!(single_top.fetched_at_ms, def_snap.fetched_at_ms);
    }
}
