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
        // 发起轮询前捕获该槽位凭据代次：在途期间换 Key 后写回将被代次校验拒绝。
        let gen_at_start = key_pool.lock().unwrap().key_generation(&route.name, &km.id);
        let secret = secrets
            .lock()
            .unwrap()
            .get_plaintext_for_key(&route.name, &km.id)
            .ok()
            .flatten();
        let secret_configured = secret.as_deref().is_some_and(|s| !s.trim().is_empty());
        // 未配置 API Key 或关闭用量查询：不发请求，也不写失败快照/覆盖已有快照状态。
        if query.is_none() || !secret_configured {
            let res = query_one_key_with_fetch(query.as_ref(), secret, fetch);
            per_key.push((km.clone(), res));
            continue;
        }
        let query_tag = query
            .as_ref()
            .map(|q| halcyon_core::key_pool::query_descriptor_tag(q, provider));
        let res = query_one_key_with_fetch(query.as_ref(), secret, fetch);
        let observed = res.fetched_at_ms.unwrap_or_else(now_ms);
        let wrote = key_pool.lock().unwrap().put_snapshot_if_generation(
            &route.name,
            &km.id,
            gen_at_start,
            res.rows.clone(),
            res.status.clone(),
            res.fetched_at_ms,
            provider,
            observed,
            query_tag.as_deref(),
        );
        if !wrote {
            // 在途期间凭据已变更：过期轮询结果不得写入池快照或旧 balance_rows。
            per_key.push((
                km.clone(),
                RouteBalance {
                    rows: Vec::new(),
                    status: "凭据已更新，等待重新查询".to_string(),
                    raw: None,
                    fetched_at_ms: None,
                },
            ));
            continue;
        }
        let entry = if res.fetched_at_ms.is_none() {
            // 同一凭据同一查询失败时沿用上次成功缓存的额度数据（若有），但保留失败 status 供 UI 区分。
            let last = key_pool
                .lock()
                .unwrap()
                .snapshot(&route.name, &km.id)
                .map(|s| (s.rows.clone(), s.fetched_at_ms));
            match last {
                Some((last_rows, last_ts)) if !last_rows.is_empty() => RouteBalance {
                    rows: last_rows,
                    status: res.status.clone(),
                    raw: res.raw.clone(),
                    fetched_at_ms: last_ts,
                },
                _ => res,
            }
        } else {
            res
        };
        per_key.push((km.clone(), entry));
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
    #[test]
    fn failed_poll_keeps_last_good_snapshot_and_success_recovers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        store.set_for_key("k1", "default", "sk-poll-key-1").unwrap();
        let secrets = Mutex::new(store);
        let route = make_route(Vec::new());
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = calls.clone();
        let fetch = move |_url: &str, _auth: &str| -> Result<serde_json::Value, String> {
            let n = calls_bg.fetch_add(1, Ordering::SeqCst) + 1;
            match n {
                1 => Ok(serde_json::json!({
                    "data": { "limits": [
                        { "unit": 3, "type": "TOKENS_LIMIT", "percentage": 100, "nextResetTime": 4_000_000_000_000i64 }
                    ] }
                })),
                2 => Err("simulated network timeout".to_string()),
                _ => Ok(serde_json::json!({
                    "data": { "limits": [
                        { "unit": 3, "type": "TOKENS_LIMIT", "percentage": 20, "nextResetTime": 4_000_000_000_000i64 }
                    ] }
                })),
            }
        };
        poll_route_snapshot(&route, &secrets, &pool, &fetch);
        let s1 = pool
            .lock()
            .unwrap()
            .snapshot("k1", "default")
            .unwrap()
            .clone();
        assert!(s1.windows.iter().any(|w| w.exhausted), "首次应有耗尽窗口");

        let failed_top = poll_route_snapshot(&route, &secrets, &pool, &fetch);
        {
            assert_eq!(
                failed_top.rows, s1.rows,
                "返回给旧 balance_rows 的行也不闪空"
            );
            assert!(failed_top.status.contains("失败"));
            let p = pool.lock().unwrap();
            let s = p.snapshot("k1", "default").unwrap();
            assert!(
                s.windows.iter().any(|w| w.exhausted),
                "失败轮询不得清空已知耗尽窗口"
            );
            assert_eq!(s.rows, s1.rows, "失败轮询不得清空已知 rows");
            assert_eq!(s.fetched_at_ms, s1.fetched_at_ms);
            assert_eq!(s.seq, s1.seq, "失败轮询不得推进 seq");
            assert_ne!(s.status, "ok", "失败状态必须与成功快照区分");
            assert!(
                s.status.contains("失败"),
                "status 应为失败说明: {}",
                s.status
            );
        }

        poll_route_snapshot(&route, &secrets, &pool, &fetch);
        {
            let p = pool.lock().unwrap();
            let s = p.snapshot("k1", "default").unwrap();
            assert_eq!(s.status, "ok");
            assert!(s.seq > s1.seq);
            assert!(!s.windows.iter().any(|w| w.exhausted));
        }
    }
    #[test]
    fn p1k_unconfigured_or_disabled_query_writes_no_failure_snapshot() {
        let tmp = TmpDir::new();
        let store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let secrets = Mutex::new(store);
        let route = make_route(Vec::new());
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let panic_fetch = |_: &str, _: &str| -> Result<serde_json::Value, String> {
            panic!("未配置 Key 或关闭查询时不得发起额度 HTTP 请求")
        };

        let top = poll_route_snapshot(&route, &secrets, &pool, &panic_fetch);
        assert!(top.status.contains("未配置 API Key"));
        assert!(pool.lock().unwrap().snapshot("k1", "default").is_none());

        pool.lock().unwrap().put_snapshot(
            "k1",
            "default",
            vec![halcyon_core::balance::QuotaRow {
                label: "5h 额度".to_string(),
                pct: Some(20),
                reset: None,
                reset_at_ms: Some(4_000_000_000_000i64),
                window_secs: Some(18_000),
                detail: None,
            }],
            "ok".to_string(),
            Some(1_000),
            halcyon_core::balance::Provider::Glm,
            1_000,
        );
        let _ = poll_route_snapshot(&route, &secrets, &pool, &panic_fetch);
        assert_eq!(
            pool.lock()
                .unwrap()
                .snapshot("k1", "default")
                .unwrap()
                .status,
            "ok"
        );

        let mut store2 =
            halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets2.json"));
        store2
            .set_for_key("k1", "default", "sk-configured-1234")
            .unwrap();
        let secrets2 = Mutex::new(store2);
        let mut route_off = route.clone();
        route_off.balance = Some(BalanceCfg {
            template: Some("none".to_string()),
            ..Default::default()
        });
        let pool2 = halcyon_core::key_pool::KeyPoolState::shared();
        let top_off = poll_route_snapshot(&route_off, &secrets2, &pool2, &panic_fetch);
        assert!(top_off.status.contains("未配置用量查询"));
        assert!(pool2.lock().unwrap().snapshot("k1", "default").is_none());
    }

    #[test]
    fn p1k_inflight_credential_change_and_query_change_invalidate_old_snapshot() {
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        store
            .set_for_key("k1", "default", "sk-old-cred-1111")
            .unwrap();
        let secrets = Mutex::new(store);
        let route = make_route(Vec::new());
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let good_ok = || {
            Ok(serde_json::json!({
                "data": { "limits": [
                    { "unit": 3, "type": "TOKENS_LIMIT", "percentage": 20, "nextResetTime": 4_000_000_000_000i64 }
                ] }
            }))
        };

        {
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
                    ..Default::default()
                },
            );
            let cfg = halcyon_core::config::ResolvedConfig::try_from(Config {
                listen: "127.0.0.1:0".to_string(),
                entries,
                ..Default::default()
            })
            .unwrap();
            let handle = halcyon_core::server::start_with_secrets(
                cfg,
                None,
                std::collections::HashMap::new(),
            )
            .unwrap();
            let mut ps = std::collections::HashMap::new();
            ps.insert(
                ("k1".to_string(), "default".to_string()),
                "sk-old-cred-1111".to_string(),
            );
            handle.configure_pool(pool.clone(), ps);

            let fetch_inflight = |_: &str, _: &str| -> Result<serde_json::Value, String> {
                handle.set_entry_key_secret("k1", "default", Some("sk-new-cred-2222".to_string()));
                good_ok()
            };
            let _ = poll_route_snapshot(&route, &secrets, &pool, &fetch_inflight);
            assert!(
                pool.lock().unwrap().snapshot("k1", "default").is_none(),
                "在途旧轮询在凭据变更后返回时不得写入过期快照"
            );
            handle.shutdown();
        }

        let pool_q = halcyon_core::key_pool::KeyPoolState::shared();
        let exhausted_fetch = |_: &str, _: &str| -> Result<serde_json::Value, String> {
            Ok(serde_json::json!({
                "data": { "limits": [
                    { "unit": 3, "type": "TOKENS_LIMIT", "percentage": 100, "nextResetTime": 4_000_000_000_000i64 }
                ] }
            }))
        };
        poll_route_snapshot(&route, &secrets, &pool_q, &exhausted_fetch);
        assert!(pool_q
            .lock()
            .unwrap()
            .snapshot("k1", "default")
            .unwrap()
            .windows
            .iter()
            .any(|w| w.exhausted));

        let fail_fetch = |_: &str, _: &str| -> Result<serde_json::Value, String> {
            Err("simulated timeout".to_string())
        };
        poll_route_snapshot(&route, &secrets, &pool_q, &fail_fetch);
        assert!(pool_q
            .lock()
            .unwrap()
            .snapshot("k1", "default")
            .unwrap()
            .windows
            .iter()
            .any(|w| w.exhausted));

        let mut route2 = route.clone();
        route2.balance.as_mut().unwrap().url =
            Some("https://open.bigmodel.cn/other/quota".to_string());
        poll_route_snapshot(&route2, &secrets, &pool_q, &fail_fetch);
        {
            let p = pool_q.lock().unwrap();
            let s = p.snapshot("k1", "default").unwrap();
            assert!(
                s.windows.iter().all(|w| !w.exhausted),
                "不同查询目标的失败结果不得沿用旧查询的耗尽窗口: {:?}",
                s.windows
            );
        }
    }
}
