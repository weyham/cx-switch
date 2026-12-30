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
) -> (RouteBalance, Option<balance::BalanceInfo>) {
    let Some(query) = query else {
        return (
            RouteBalance {
                rows: Vec::new(),
                status: "未配置用量查询".to_string(),
                raw: None,
                fetched_at_ms: None,
            },
            None,
        );
    };
    let auth = secret
        .filter(|k| !k.trim().is_empty())
        .map(|k| format!("Bearer {k}"));
    match auth {
        None => (
            RouteBalance {
                rows: Vec::new(),
                status: "未配置 API Key".to_string(),
                raw: None,
                fetched_at_ms: None,
            },
            None,
        ),
        Some(auth) => match fetch(&query.url, &auth) {
            Ok(body) => {
                let raw = serde_json::to_string_pretty(&body).ok();
                let balance_info = balance::parse_balance_info(&query.spec, &body, query.provider);
                match balance::parse_resolved(query, &body) {
                    Ok(rows) => (
                        RouteBalance {
                            rows,
                            status: "ok".to_string(),
                            raw,
                            fetched_at_ms: Some(now_ms()),
                        },
                        balance_info,
                    ),
                    Err(e) => (
                        RouteBalance {
                            rows: Vec::new(),
                            status: format!("解析失败：{e}"),
                            raw,
                            fetched_at_ms: None,
                        },
                        None,
                    ),
                }
            }
            Err(e) => (
                RouteBalance {
                    rows: Vec::new(),
                    status: format!("查询失败：{e}"),
                    raw: None,
                    fetched_at_ms: None,
                },
                None,
            ),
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
    let outcome =
        poll_route_snapshot_with_outcome(&route, &state.secrets, &state.key_pool, &|url, auth| {
            balance::fetch_json(url, auth)
        });
    let (result, updated) = apply_poll_outcome_locked(
        &state.balance_rounds,
        &state.balance_rows,
        &route.name,
        &outcome,
    );
    if updated {
        let _ = app.emit(
            "balance-updated",
            serde_json::json!({ "entry_key": route.name }),
        );
    }
    Some(result)
}

/// 整轮轮询结果：供 UI `balance_rows` 使用的单入口结果，以及该轮是否被采纳发布。
pub(crate) struct PollRoundOutcome {
    pub balance: RouteBalance,
    pub accepted: bool,
    pub round_id: u64,
}

fn apply_poll_outcome_locked(
    rounds: &std::sync::Mutex<std::collections::HashMap<String, u64>>,
    cache: &std::sync::Mutex<std::collections::HashMap<String, RouteBalance>>,
    entry_key: &str,
    outcome: &PollRoundOutcome,
) -> (RouteBalance, bool) {
    // 固定锁序：先 balance_rounds 后 balance_rows；仅纯内存比较与写入，锁释放后调用方才 emit。
    let mut r = rounds.lock().unwrap();
    let mut c = cache.lock().unwrap();
    apply_poll_outcome_to_cache(&mut r, &mut c, entry_key, outcome)
}

/// 写入 UI `balance_rows`：仅当池已采纳且 `round_id` 大于该入口 UI 已写入轮次时才写 rows+round；
/// 反序到达的已采纳旧轮或池已拒绝轮返回当前缓存值且 `updated=false`（不触发 emit）。
fn apply_poll_outcome_to_cache(
    rounds: &mut std::collections::HashMap<String, u64>,
    cache: &mut std::collections::HashMap<String, RouteBalance>,
    entry_key: &str,
    outcome: &PollRoundOutcome,
) -> (RouteBalance, bool) {
    let prev_round = rounds.get(entry_key).copied().unwrap_or(0);
    if outcome.accepted && outcome.round_id > prev_round {
        rounds.insert(entry_key.to_string(), outcome.round_id);
        cache.insert(entry_key.to_string(), outcome.balance.clone());
        return (outcome.balance.clone(), true);
    }
    (
        cache
            .get(entry_key)
            .cloned()
            .unwrap_or_else(|| outcome.balance.clone()),
        false,
    )
}

fn top_route_balance(
    route: &halcyon_core::config::Route,
    per_key: &[(halcyon_core::config::EntryKeyMeta, RouteBalance)],
) -> RouteBalance {
    if route.keys.is_empty() {
        per_key
            .iter()
            .next()
            .map(|(_, r)| r.clone())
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

/// 测试兼容包装：返回本轮结果对象（生产 `poll_entry` 使用带 `accepted` 的 `poll_route_snapshot_with_outcome`）。
#[cfg(test)]
pub(crate) fn poll_route_snapshot(
    route: &halcyon_core::config::Route,
    secrets: &std::sync::Mutex<halcyon_core::secrets::SecretsStore>,
    key_pool: &halcyon_core::key_pool::SharedKeyPool,
    fetch: &dyn Fn(&str, &str) -> Result<serde_json::Value, String>,
) -> RouteBalance {
    poll_route_snapshot_with_outcome(route, secrets, key_pool, fetch).balance
}

/// 轮询核心（可注入 mock 取数函数测试，不依赖 Tauri AppHandle）：
/// 网络在锁外逐 Key 获取，整轮在单次池锁内按入口 `round_id` 与逐槽凭据代次双重条件提交。
pub(crate) fn poll_route_snapshot_with_outcome(
    route: &halcyon_core::config::Route,
    secrets: &std::sync::Mutex<halcyon_core::secrets::SecretsStore>,
    key_pool: &halcyon_core::key_pool::SharedKeyPool,
    fetch: &dyn Fn(&str, &str) -> Result<serde_json::Value, String>,
) -> PollRoundOutcome {
    // 轮询开始时即分配递增轮次号（短暂持锁后释放，网络查询在锁外进行）。
    let round_id = key_pool.lock().unwrap().begin_poll_round(&route.name);
    let query = balance::resolve_query(route);
    let provider = balance::route_provider(route);
    let keys_meta = halcyon_core::key_pool::effective_keys_for_route(route);
    struct KeyPollItem {
        km: halcyon_core::config::EntryKeyMeta,
        gen_at_start: u64,
        write_to_pool: bool,
        query_tag: Option<String>,
        res: RouteBalance,
        balance_info: Option<balance::BalanceInfo>,
    }
    let mut fetched: Vec<KeyPollItem> = Vec::new();
    for km in keys_meta.iter().filter(|km| km.enabled) {
        let gen_at_start = key_pool.lock().unwrap().key_generation(&route.name, &km.id);
        let secret = secrets
            .lock()
            .unwrap()
            .get_plaintext_for_key(&route.name, &km.id)
            .ok()
            .flatten();
        let secret_configured = secret.as_deref().is_some_and(|s| !s.trim().is_empty());
        let write_to_pool = query.is_some() && secret_configured;
        let query_tag = query
            .as_ref()
            .map(|q| halcyon_core::key_pool::query_descriptor_tag(q, provider));
        let (res, balance_info) = query_one_key_with_fetch(query.as_ref(), secret, fetch);
        fetched.push(KeyPollItem {
            km: km.clone(),
            gen_at_start,
            write_to_pool,
            query_tag,
            res,
            balance_info,
        });
    }

    let mut slot_wrote = vec![false; fetched.len()];
    let mut slot_last: Vec<Option<(Vec<halcyon_core::balance::QuotaRow>, Option<i64>)>> =
        vec![None; fetched.len()];
    let accepted = {
        let mut pool = key_pool.lock().unwrap();
        pool.commit_poll_round(&route.name, round_id, |p| {
            for (idx, item) in fetched.iter().enumerate() {
                if !item.write_to_pool {
                    slot_wrote[idx] = true;
                    continue;
                }
                let observed = item.res.fetched_at_ms.unwrap_or_else(now_ms);
                let wrote = p.put_snapshot_if_generation(
                    &route.name,
                    &item.km.id,
                    item.gen_at_start,
                    item.res.rows.clone(),
                    item.res.status.clone(),
                    item.res.fetched_at_ms,
                    provider,
                    observed,
                    item.query_tag.as_deref(),
                );
                slot_wrote[idx] = wrote;
                if wrote && item.res.fetched_at_ms.is_none() {
                    slot_last[idx] = p
                        .snapshot(&route.name, &item.km.id)
                        .map(|s| (s.rows.clone(), s.fetched_at_ms));
                }
                if wrote && item.res.fetched_at_ms.is_some() {
                    p.set_snapshot_balance(&route.name, &item.km.id, item.balance_info.clone());
                }
            }
        })
    };

    let mut per_key: Vec<(halcyon_core::config::EntryKeyMeta, RouteBalance)> = Vec::new();
    for (idx, item) in fetched.into_iter().enumerate() {
        let km = item.km;
        let res = item.res;
        if !item.write_to_pool {
            per_key.push((km, res));
            continue;
        }
        if !slot_wrote[idx] {
            per_key.push((
                km,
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
            match slot_last[idx].take() {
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
        per_key.push((km, entry));
    }

    PollRoundOutcome {
        balance: top_route_balance(route, &per_key),
        accepted,
        round_id,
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
                quota_expected: true,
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
    fn http_post_local(addr: std::net::SocketAddr, body: &serde_json::Value) -> (u16, String) {
        use std::io::{Read, Write};
        let raw_body = serde_json::to_string(body).unwrap();
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let head = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            raw_body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(raw_body.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let sep = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let code = String::from_utf8_lossy(&raw[..sep])
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (code, String::from_utf8_lossy(&raw[sep + 4..]).to_string())
    }

    struct LoopbackUpstream {
        addr: std::net::SocketAddr,
        auths: Arc<Mutex<Vec<String>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for LoopbackUpstream {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    fn start_loopback_upstream() -> LoopbackUpstream {
        start_loopback_upstream_mode(false)
    }

    fn start_loopback_upstream_mode(ka_quota_429: bool) -> LoopbackUpstream {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let auths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let auths_bg = auths.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop.clone();
        let join = std::thread::spawn(move || {
            while !stop_bg.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let auths_c = auths_bg.clone();
                        std::thread::spawn(move || {
                            // Windows 非阻塞 listener accept 出的 socket 可能继承非阻塞模式，必须切回阻塞。
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let Ok(cloned) = stream.try_clone() else {
                                return;
                            };
                            let mut reader = BufReader::new(cloned);
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            let mut content_len = 0usize;
                            let mut conn_auth = String::new();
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
                                        let val = v.trim().to_string();
                                        auths_c.lock().unwrap().push(val.clone());
                                        conn_auth = val;
                                    }
                                }
                            }
                            let mut body = vec![0u8; content_len];
                            if reader.read_exact(&mut body).is_err() {
                                return;
                            }
                            let is_ka = conn_auth == "Bearer sk-barrier-key-a-11111111";
                            let (status_line, reply_body): (&str, &[u8]) = if ka_quota_429 && is_ka
                            {
                                (
                                        "HTTP/1.1 429 Too Many Requests",
                                        br#"{"error":{"type":"insufficient_quota","code":"insufficient_quota","message":"5h quota exhausted"}}"#,
                                    )
                            } else {
                                ("HTTP/1.1 200 OK", br#"{"servedBy":"ok"}"#)
                            };
                            let resp = format!(
                                "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                reply_body.len()
                            );
                            if stream.write_all(resp.as_bytes()).is_err()
                                || stream.write_all(reply_body).is_err()
                                || stream.flush().is_err()
                            {
                                return;
                            }
                            let _ = stream.shutdown(std::net::Shutdown::Write);
                            let mut sink = Vec::new();
                            let _ = reader.read_to_end(&mut sink);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        });
        LoopbackUpstream {
            addr,
            auths,
            stop,
            join: Some(join),
        }
    }

    fn glm_month_body(pct: i64, reset_ms: i64) -> serde_json::Value {
        serde_json::json!({
            "data": { "limits": [
                { "type": "TIME_LIMIT", "unit": 5, "percentage": pct, "nextResetTime": reset_ms },
                { "unit": 3, "percentage": 10, "nextResetTime": reset_ms }
            ] }
        })
    }

    #[test]
    fn p1pr_barrier_first_round_no_half_publish_both_sessions_correct_after_release() {
        use halcyon_core::config::{Config, EntryModel, Preset, ResolvedConfig, UpstreamEntry};
        use std::sync::atomic::{AtomicBool, Ordering};

        let upstream = start_loopback_upstream();
        let keys = vec![
            EntryKeyMeta {
                id: "default".to_string(),
                label: "KeyA备注".to_string(),
                enabled: true,
                priority: 0,
            },
            EntryKeyMeta {
                id: "k2".to_string(),
                label: "KeyB备注".to_string(),
                enabled: true,
                priority: 1,
            },
        ];
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            "pool".to_string(),
            UpstreamEntry {
                display_name: "Pool".to_string(),
                enabled: true,
                preset: Some(Preset::Glm),
                upstream: format!("http://{}/v1", upstream.addr),
                models: vec![EntryModel {
                    id: "glm-x".to_string(),
                    ..Default::default()
                }],
                keys: Some(keys),
                balance: Some(BalanceCfg {
                    url: Some("http://127.0.0.1:1/mock-quota".to_string()),
                    template: Some("glm".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let resolved = ResolvedConfig::try_from(Config {
            listen: "127.0.0.1:0".to_string(),
            entries,
            ..Default::default()
        })
        .unwrap();
        let route = resolved.routes[0].clone();
        assert!(balance::resolve_query(&route).is_some());

        const KA: &str = "sk-barrier-key-a-11111111";
        const KB: &str = "sk-barrier-key-b-22222222";
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.0.join("secrets.json"));
        store.set_for_key("pool", "default", KA).unwrap();
        store.set_for_key("pool", "k2", KB).unwrap();
        let secrets = Arc::new(Mutex::new(store));

        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let mut initial = std::collections::HashMap::new();
        initial.insert("pool".to_string(), KA.to_string());
        let handle = halcyon_core::server::start_with_secrets(resolved, None, initial).unwrap();
        let mut ps = std::collections::HashMap::new();
        ps.insert(("pool".to_string(), "default".to_string()), KA.to_string());
        ps.insert(("pool".to_string(), "k2".to_string()), KB.to_string());
        handle.configure_pool(pool.clone(), ps);

        let label_store =
            Arc::new(halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(&tmp.0));
        handle.configure_recent_key_usage(label_store.clone());

        let t_old = uuid::Uuid::new_v4().to_string();
        let t_new = uuid::Uuid::new_v4().to_string();
        assert_ne!(t_old, t_new);
        let body_old =
            serde_json::json!({"model":"hcy-pool/glm-x","prompt_cache_key":t_old,"input":"ping"});
        let body_new =
            serde_json::json!({"model":"hcy-pool/glm-x","prompt_cache_key":t_new,"input":"ping"});

        let s0 = http_post_local(handle.addr(), &body_old);
        assert_eq!(s0.0, 200, "{:?}", s0.1);
        assert_eq!(
            upstream.auths.lock().unwrap().last().cloned(),
            Some(format!("Bearer {KA}"))
        );
        assert!(pool
            .lock()
            .unwrap()
            .mapping_is_provisional("pool", &body_old, "glm-x"));

        let k1_fetched = Arc::new(AtomicBool::new(false));
        let k2_started = Arc::new(AtomicBool::new(false));
        let release_k2 = Arc::new(AtomicBool::new(false));
        let now = now_ms();
        let fetch_state = (
            k1_fetched.clone(),
            k2_started.clone(),
            release_k2.clone(),
            now,
        );
        let fetch = move |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
            let (k1f, k2s, rel, now) = &fetch_state;
            if auth == format!("Bearer {KA}") {
                k1f.store(true, Ordering::SeqCst);
                Ok(glm_month_body(30, now + 900_000))
            } else if auth == format!("Bearer {KB}") {
                k2s.store(true, Ordering::SeqCst);
                let t0 = std::time::Instant::now();
                while !rel.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(glm_month_body(30, now + 300_000))
            } else {
                Err("unexpected auth".to_string())
            }
        };

        let route_c = route.clone();
        let secrets_c = secrets.clone();
        let pool_c = pool.clone();
        let poll_join = std::thread::spawn(move || {
            poll_route_snapshot(&route_c, &secrets_c, &pool_c, &fetch);
        });

        let t0 = std::time::Instant::now();
        while !(k1_fetched.load(Ordering::SeqCst) && k2_started.load(Ordering::SeqCst))
            && t0.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(k1_fetched.load(Ordering::SeqCst) && k2_started.load(Ordering::SeqCst));

        assert!(
            pool.lock().unwrap().snapshot("pool", "default").is_none(),
            "首轮 Key1 成功而 Key2 在途时不得把半轮结果提前写进共享快照池"
        );
        let r_old = http_post_local(handle.addr(), &body_old);
        assert_eq!(r_old.0, 200, "{:?}", r_old.1);
        assert_eq!(
            upstream.auths.lock().unwrap().last().cloned(),
            Some(format!("Bearer {KA}"))
        );
        assert!(pool
            .lock()
            .unwrap()
            .mapping_is_provisional("pool", &body_old, "glm-x"));
        assert_eq!(
            label_store.label_for(&t_old, "pool").as_deref(),
            Some("KeyA备注")
        );

        let r_new = http_post_local(handle.addr(), &body_new);
        assert_eq!(r_new.0, 200, "{:?}", r_new.1);
        assert_eq!(
            upstream.auths.lock().unwrap().last().cloned(),
            Some(format!("Bearer {KA}"))
        );
        assert!(pool
            .lock()
            .unwrap()
            .mapping_is_provisional("pool", &body_new, "glm-x"));
        assert_eq!(
            label_store.label_for(&t_new, "pool").as_deref(),
            Some("KeyA备注")
        );

        release_k2.store(true, Ordering::SeqCst);
        poll_join.join().unwrap();

        for body in [&body_old, &body_new] {
            for expect_step in [1, 2] {
                let r_b = http_post_local(handle.addr(), body);
                assert_eq!(
                    r_b.0,
                    200,
                    "body={:?} auths={:?}",
                    r_b.1,
                    upstream.auths.lock().unwrap()
                );
                assert_eq!(
                    upstream.auths.lock().unwrap().last().cloned(),
                    Some(format!("Bearer {KB}")),
                    "放行后第 {expect_step} 次应走 Key2"
                );
                assert!(!pool
                    .lock()
                    .unwrap()
                    .mapping_is_provisional("pool", body, "glm-x"));
            }
        }
        assert_eq!(
            label_store.label_for(&t_old, "pool").as_deref(),
            Some("KeyB备注")
        );
        assert_eq!(
            label_store.label_for(&t_new, "pool").as_deref(),
            Some("KeyB备注")
        );

        assert_eq!(
            upstream.auths.lock().unwrap().as_slice(),
            [
                format!("Bearer {KA}"),
                format!("Bearer {KA}"),
                format!("Bearer {KA}"),
                format!("Bearer {KB}"),
                format!("Bearer {KB}"),
                format!("Bearer {KB}"),
                format!("Bearer {KB}"),
            ]
        );

        handle.shutdown();
        drop(label_store);
    }

    #[test]
    fn p1pr_poll_round_partial_failure_and_total_failure_provisional_semantics() {
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.0.join("secrets.json"));
        store.set_for_key("k1", "default", "sk-p-a-111111").unwrap();
        store.set_for_key("k1", "k2", "sk-p-b-222222").unwrap();
        let secrets = Mutex::new(store);
        let keys = vec![
            EntryKeyMeta {
                id: "default".to_string(),
                label: "A".to_string(),
                enabled: true,
                priority: 0,
            },
            EntryKeyMeta {
                id: "k2".to_string(),
                label: "B".to_string(),
                enabled: true,
                priority: 1,
            },
        ];
        let route = make_route(keys);
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let cfg_all: std::collections::HashSet<String> = ["default".to_string(), "k2".to_string()]
            .into_iter()
            .collect();

        let body_partial = serde_json::json!({"prompt_cache_key": "p1pr-partial"});
        let body_allfail = serde_json::json!({"prompt_cache_key": "p1pr-allfail"});
        {
            let chosen = pool
                .lock()
                .unwrap()
                .select_key(&halcyon_core::key_pool::SelectParams {
                    entry_key: "k1",
                    real_model: "glm-x",
                    provider: halcyon_core::balance::Provider::Glm,
                    keys_meta: &route.keys,
                    configured_key_ids: &cfg_all,
                    body: &body_partial,
                    now_ms: now_ms(),
                    quota_expected: true,
                });
            assert_eq!(chosen.as_deref(), Some("default"));
        }
        let fetch_partial = |_: &str, auth: &str| -> Result<serde_json::Value, String> {
            if auth.contains("sk-p-a-") {
                Err("simulated timeout".to_string())
            } else {
                Ok(glm_month_body(20, now_ms() + 300_000))
            }
        };
        poll_route_snapshot(&route, &secrets, &pool, &fetch_partial);
        {
            let mut p = pool.lock().unwrap();
            assert!(
                p.snapshot("k1", "k2").is_some(),
                "k2 健康快照必须写入，不被 default 失败阻断"
            );
            assert_eq!(
                p.select_key(&halcyon_core::key_pool::SelectParams {
                    entry_key: "k1",
                    real_model: "glm-x",
                    provider: halcyon_core::balance::Provider::Glm,
                    keys_meta: &route.keys,
                    configured_key_ids: &cfg_all,
                    body: &body_partial,
                    now_ms: now_ms(),
                    quota_expected: true,
                })
                .as_deref(),
                Some("k2")
            );
            assert!(!p.mapping_is_provisional("k1", &body_partial, "glm-x"));
        }

        let pool_allfail = halcyon_core::key_pool::KeyPoolState::shared();
        {
            let chosen =
                pool_allfail
                    .lock()
                    .unwrap()
                    .select_key(&halcyon_core::key_pool::SelectParams {
                        entry_key: "k1",
                        real_model: "glm-x",
                        provider: halcyon_core::balance::Provider::Glm,
                        keys_meta: &route.keys,
                        configured_key_ids: &cfg_all,
                        body: &body_allfail,
                        now_ms: now_ms(),
                        quota_expected: true,
                    });
            assert_eq!(chosen.as_deref(), Some("default"));
        }
        let fetch_allfail = |_: &str, _: &str| -> Result<serde_json::Value, String> {
            Err("network down".to_string())
        };
        poll_route_snapshot(&route, &secrets, &pool_allfail, &fetch_allfail);
        {
            let mut p = pool_allfail.lock().unwrap();
            assert_eq!(
                p.select_key(&halcyon_core::key_pool::SelectParams {
                    entry_key: "k1",
                    real_model: "glm-x",
                    provider: halcyon_core::balance::Provider::Glm,
                    keys_meta: &route.keys,
                    configured_key_ids: &cfg_all,
                    body: &body_allfail,
                    now_ms: now_ms(),
                    quota_expected: true,
                })
                .as_deref(),
                Some("default")
            );
            assert!(
                p.mapping_is_provisional("k1", &body_allfail, "glm-x"),
                "整轮失败须保持 provisional"
            );
        }
    }
    fn glm_5h_body(pct: i64, reset_ms: Option<i64>) -> serde_json::Value {
        serde_json::json!({
            "data": { "limits": [
                { "unit": 3, "percentage": pct, "nextResetTime": reset_ms }
            ] }
        })
    }

    fn five_h_pct(
        pool: &halcyon_core::key_pool::SharedKeyPool,
        entry: &str,
        kid: &str,
    ) -> Option<i64> {
        pool.lock()
            .unwrap()
            .snapshot(entry, kid)
            .and_then(|s| s.rows.iter().find(|r| r.label == "5h 额度"))
            .and_then(|r| r.pct)
    }

    #[test]
    fn p1cc_poll_barrier_stale_k1_result_keeps_429_cooldown_new_session_direct_k2() {
        use halcyon_core::config::{Config, EntryModel, Preset, ResolvedConfig, UpstreamEntry};
        use std::sync::atomic::{AtomicBool, Ordering};

        let upstream = start_loopback_upstream_mode(true); // KA 对上游请求回 429 配额错误，KB 回 200
        const KA: &str = "sk-barrier-key-a-11111111";
        const KB: &str = "sk-barrier-key-b-22222222";
        let keys = vec![
            EntryKeyMeta {
                id: "default".to_string(),
                label: "KeyA".to_string(),
                enabled: true,
                priority: 0,
            },
            EntryKeyMeta {
                id: "k2".to_string(),
                label: "KeyB".to_string(),
                enabled: true,
                priority: 1,
            },
        ];
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            "pool".to_string(),
            UpstreamEntry {
                display_name: "Pool".to_string(),
                enabled: true,
                preset: Some(Preset::Glm),
                upstream: format!("http://{}/v1", upstream.addr),
                models: vec![EntryModel {
                    id: "glm-x".to_string(),
                    ..Default::default()
                }],
                keys: Some(keys),
                balance: Some(BalanceCfg {
                    url: Some("http://127.0.0.1:1/mock-quota".to_string()),
                    template: Some("glm".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let resolved = ResolvedConfig::try_from(Config {
            listen: "127.0.0.1:0".to_string(),
            entries,
            ..Default::default()
        })
        .unwrap();
        let route = resolved.routes[0].clone();
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.0.join("secrets.json"));
        store.set_for_key("pool", "default", KA).unwrap();
        store.set_for_key("pool", "k2", KB).unwrap();
        let secrets = Arc::new(Mutex::new(store));
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let mut initial = std::collections::HashMap::new();
        initial.insert("pool".to_string(), KA.to_string());
        let handle = halcyon_core::server::start_with_secrets(resolved, None, initial).unwrap();
        let mut ps = std::collections::HashMap::new();
        ps.insert(("pool".to_string(), "default".to_string()), KA.to_string());
        ps.insert(("pool".to_string(), "k2".to_string()), KB.to_string());
        handle.configure_pool(pool.clone(), ps);

        // Round 0：较早一次成功轮询（K1 5h 无 reset）。
        let fetch_r0 = |_: &str, _: &str| Ok(glm_5h_body(20, None));
        poll_route_snapshot(&route, &secrets, &pool, &fetch_r0);
        assert_eq!(five_h_pct(&pool, "pool", "default"), Some(20));

        // Round 1：K1 立即返回较早成功结果暂存，K2 被屏障阻塞。
        let ka_done = Arc::new(AtomicBool::new(false));
        let kb_started = Arc::new(AtomicBool::new(false));
        let release_kb = Arc::new(AtomicBool::new(false));
        let (ka_c, kb_c, rel_c) = (ka_done.clone(), kb_started.clone(), release_kb.clone());
        let fetch_r1 = move |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
            if auth == format!("Bearer {KA}") {
                let out = Ok(glm_5h_body(20, None));
                ka_c.store(true, Ordering::SeqCst);
                out
            } else if auth == format!("Bearer {KB}") {
                kb_c.store(true, Ordering::SeqCst);
                let t0 = std::time::Instant::now();
                while !rel_c.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(glm_5h_body(20, None))
            } else {
                Err("unexpected auth".to_string())
            }
        };
        let (route_c, secrets_c, pool_c) = (route.clone(), secrets.clone(), pool.clone());
        let join = std::thread::spawn(move || {
            poll_route_snapshot(&route_c, &secrets_c, &pool_c, &fetch_r1);
        });
        let t0 = std::time::Instant::now();
        while !(ka_done.load(Ordering::SeqCst) && kb_started.load(Ordering::SeqCst))
            && t0.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(ka_done.load(Ordering::SeqCst) && kb_started.load(Ordering::SeqCst));
        // 保证 K1 缓冲快照的 fetched_at_ms 严格早于接下来 429 冷却的 set_at_ms（留足毫秒裕量）。
        std::thread::sleep(Duration::from_millis(50));

        // K1 收到上游 429 → 产生无 reset 冷却并切备用 K2 返回 200。
        let body0 = serde_json::json!({"model":"hcy-pool/glm-x","prompt_cache_key":uuid::Uuid::new_v4().to_string(),"input":"p"});
        assert_eq!(http_post_local(handle.addr(), &body0).0, 200);
        assert!(pool
            .lock()
            .unwrap()
            .key_has_active_cooldown("pool", "default", now_ms()));
        let ka_hits_before = upstream
            .auths
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.as_str() == format!("Bearer {KA}"))
            .count();
        assert_eq!(ka_hits_before, 1, "首次请求打 K1 一次返回 429");

        // 放行 K2，Round 1 旧结果原子发布（K1 缓冲快照 seq 前进但 fetched_at_ms 早于 429）。
        release_kb.store(true, Ordering::SeqCst);
        join.join().unwrap();
        assert!(
            pool.lock()
                .unwrap()
                .key_has_active_cooldown("pool", "default", now_ms()),
            "Round 1 旧成功快照晚发布不得冲掉 K1 在途期间产生的 429 冷却"
        );

        // 新会话必须直接走 K2，不再打 K1（K1 命中数保持 1）。
        let body_new = serde_json::json!({"model":"hcy-pool/glm-x","prompt_cache_key":uuid::Uuid::new_v4().to_string(),"input":"p"});
        assert_eq!(http_post_local(handle.addr(), &body_new).0, 200);
        assert_eq!(
            upstream.auths.lock().unwrap().last().cloned(),
            Some(format!("Bearer {KB}")),
            "冷却保持时新会话应直接请求 K2"
        );
        let ka_hits_after = upstream
            .auths
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.as_str() == format!("Bearer {KA}"))
            .count();
        assert_eq!(ka_hits_after, 1, "已耗尽冷却中的 K1 不得被新会话再次调用");

        // 下一次更晚的成功轮询（fetched_at_ms 严格晚于冷却 set_at_ms）才解除 K1 冷却。
        std::thread::sleep(Duration::from_millis(10));
        let fetch_r2 = |_: &str, _: &str| Ok(glm_5h_body(20, None));
        poll_route_snapshot(&route, &secrets, &pool, &fetch_r2);
        assert!(
            !pool
                .lock()
                .unwrap()
                .key_has_active_cooldown("pool", "default", now_ms()),
            "下一轮更晚成功快照应解除 K1 冷却"
        );
        handle.shutdown();
    }

    #[test]
    fn p1cc_nested_poll_stale_outer_round_must_not_overwrite_newer_round() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.0.join("secrets.json"));
        store
            .set_for_key("k1", "default", "sk-nest-a-111111")
            .unwrap();
        store.set_for_key("k1", "k2", "sk-nest-b-222222").unwrap();
        let secrets = Arc::new(Mutex::new(store));
        let keys = vec![
            EntryKeyMeta {
                id: "default".to_string(),
                label: "A".to_string(),
                enabled: true,
                priority: 0,
            },
            EntryKeyMeta {
                id: "k2".to_string(),
                label: "B".to_string(),
                enabled: true,
                priority: 1,
            },
        ];
        let route = make_route(keys);
        let pool = halcyon_core::key_pool::KeyPoolState::shared();

        let outer_k1_done = Arc::new(AtomicBool::new(false));
        let nested_done = Arc::new(AtomicBool::new(false));
        let inner_accepted = Arc::new(AtomicBool::new(false));
        let cache: Arc<Mutex<std::collections::HashMap<String, RouteBalance>>> =
            Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cache_rounds: Arc<Mutex<std::collections::HashMap<String, u64>>> =
            Arc::new(Mutex::new(std::collections::HashMap::new()));
        let (ok1, nd, ia) = (
            outer_k1_done.clone(),
            nested_done.clone(),
            inner_accepted.clone(),
        );
        let (route_c, secrets_c, pool_c) = (route.clone(), secrets.clone(), pool.clone());
        let cache_c = cache.clone();
        let cache_rounds_c = cache_rounds.clone();

        let inner_fetch = |_: &str, auth: &str| -> Result<serde_json::Value, String> {
            if auth.contains("sk-nest-a-") {
                Ok(glm_5h_body(100, Some(now_ms() + 3_600_000)))
            } else {
                Ok(glm_5h_body(29, Some(now_ms() + 3_600_000)))
            }
        };

        let outer_fetch = move |_: &str, auth: &str| -> Result<serde_json::Value, String> {
            if auth.contains("sk-nest-a-") {
                let out = Ok(glm_5h_body(12, Some(now_ms() + 3_600_000)));
                ok1.store(true, Ordering::SeqCst);
                out
            } else {
                // K2 在途回调内嵌套完成同入口新一轮（K1=100%、K2=29%）。
                let inner_outcome =
                    poll_route_snapshot_with_outcome(&route_c, &secrets_c, &pool_c, &inner_fetch);
                let mut rr = cache_rounds_c.lock().unwrap();
                let mut cc = cache_c.lock().unwrap();
                apply_poll_outcome_to_cache(&mut rr, &mut cc, &route_c.name, &inner_outcome);
                ia.store(inner_outcome.accepted, Ordering::SeqCst);
                nd.store(true, Ordering::SeqCst);
                Ok(glm_5h_body(28, Some(now_ms() + 3_600_000)))
            }
        };

        let (route_o, secrets_o, pool_o) = (route.clone(), secrets.clone(), pool.clone());
        let outer_join = std::thread::spawn(move || {
            poll_route_snapshot_with_outcome(&route_o, &secrets_o, &pool_o, &outer_fetch)
        });
        let outer_outcome = outer_join.join().unwrap();
        assert!(outer_k1_done.load(Ordering::SeqCst) && nested_done.load(Ordering::SeqCst));
        assert!(inner_accepted.load(Ordering::SeqCst), "内层新轮必须被采纳");
        assert!(
            !outer_outcome.accepted,
            "已被内层新轮取代的外层旧轮必须整轮拒绝"
        );

        // UI balance_rows 缓存：内层 accepted 已写入 K1=100%；外层 rejected 不写缓存且返回当前缓存。
        {
            let mut r = cache_rounds.lock().unwrap();
            let mut c = cache.lock().unwrap();
            let before_outer = c.get(&route.name).unwrap().rows[0].pct;
            assert_eq!(before_outer, Some(100));
            let (ret_after_outer, _) =
                apply_poll_outcome_to_cache(&mut r, &mut c, &route.name, &outer_outcome);
            assert_eq!(c.get(&route.name).unwrap().rows[0].pct, Some(100));
            assert_eq!(ret_after_outer.rows[0].pct, Some(100));
        }

        // 新会话选择仍按内层新轮事实选 K2（K1=100% 耗尽被排除，K2=29% 可选）。
        let configured: std::collections::HashSet<String> =
            ["default".to_string(), "k2".to_string()]
                .into_iter()
                .collect();
        let body_new = serde_json::json!({"prompt_cache_key": "post-nested-new-session"});
        assert_eq!(
            pool.lock()
                .unwrap()
                .select_key(&halcyon_core::key_pool::SelectParams {
                    entry_key: &route.name,
                    real_model: "glm-x",
                    provider: halcyon_core::balance::Provider::Glm,
                    keys_meta: &route.keys,
                    configured_key_ids: &configured,
                    body: &body_new,
                    now_ms: now_ms(),
                    quota_expected: true,
                })
                .as_deref(),
            Some("k2"),
            "旧轮覆盖被拒绝后新会话必须仍选 K2 而非 K1 default"
        );

        assert_eq!(
            five_h_pct(&pool, "k1", "default"),
            Some(100),
            "外层旧轮 K1=12% 不得覆盖嵌套已完成新轮的 K1=100%"
        );
        assert_eq!(
            five_h_pct(&pool, "k1", "k2"),
            Some(29),
            "外层旧轮 K2=28% 不得覆盖嵌套已完成新轮的 K2=29%"
        );
    }
    fn p2_out(round_id: u64, pct: i64, accepted: bool) -> PollRoundOutcome {
        PollRoundOutcome {
            balance: RouteBalance {
                rows: vec![halcyon_core::balance::QuotaRow {
                    label: "5h 额度".to_string(),
                    pct: Some(pct),
                    reset: None,
                    reset_at_ms: None,
                    window_secs: Some(18_000),
                    detail: None,
                }],
                status: "ok".to_string(),
                raw: None,
                fetched_at_ms: Some(1_000 + round_id as i64),
            },
            accepted,
            round_id,
        }
    }

    fn pct_of_rb(rb: &RouteBalance) -> Option<i64> {
        rb.rows.first().and_then(|r| r.pct)
    }

    #[test]
    fn p2_ui_two_accepted_reverse_application_and_rejected_round_semantics() {
        let rounds = std::sync::Mutex::new(std::collections::HashMap::new());
        let cache = std::sync::Mutex::new(std::collections::HashMap::new());

        // 两个 accepted 轮次反序应用：先应用 round_id=2 (100)，后应用 round_id=1 (12)。
        let (ret2, upd2) = apply_poll_outcome_locked(&rounds, &cache, "k1", &p2_out(2, 100, true));
        assert!(upd2);
        assert_eq!(pct_of_rb(&ret2), Some(100));

        let (ret1, upd1) = apply_poll_outcome_locked(&rounds, &cache, "k1", &p2_out(1, 12, true));
        assert!(!upd1, "反序旧 accepted 轮不得标记更新（不触发 emit）");
        assert_eq!(
            pct_of_rb(&ret1),
            Some(100),
            "反序旧轮须返回当前缓存值 100 而非旧值 12"
        );
        assert_eq!(pct_of_rb(&cache.lock().unwrap()["k1"]), Some(100));
        assert_eq!(rounds.lock().unwrap().get("k1").copied(), Some(2));

        // 正序应用 round 3、round 4 正常更新。
        assert!(apply_poll_outcome_locked(&rounds, &cache, "k1", &p2_out(3, 88, true)).1);
        assert!(apply_poll_outcome_locked(&rounds, &cache, "k1", &p2_out(4, 66, true)).1);
        assert_eq!(pct_of_rb(&cache.lock().unwrap()["k1"]), Some(66));

        // accepted=false 即使 round_id 更大也不写缓存、不推进已写入轮次号，也不阻挡后续更小 round 的 accepted 写入。
        let (_, upd_rej) = apply_poll_outcome_locked(&rounds, &cache, "k1", &p2_out(99, 55, false));
        assert!(!upd_rej);
        assert_eq!(pct_of_rb(&cache.lock().unwrap()["k1"]), Some(66));
        assert_eq!(rounds.lock().unwrap().get("k1").copied(), Some(4));
        let (_, upd5) = apply_poll_outcome_locked(&rounds, &cache, "k1", &p2_out(5, 44, true));
        assert!(upd5);
        assert_eq!(pct_of_rb(&cache.lock().unwrap()["k1"]), Some(44));
        assert_eq!(rounds.lock().unwrap().get("k1").copied(), Some(5));

        // 不同入口互相隔离。
        let (_, upd_other) =
            apply_poll_outcome_locked(&rounds, &cache, "other", &p2_out(1, 33, true));
        assert!(upd_other);
        assert_eq!(pct_of_rb(&cache.lock().unwrap()["k1"]), Some(44));
        assert_eq!(pct_of_rb(&cache.lock().unwrap()["other"]), Some(33));
    }

    type RoundLogEntry = (u64, bool, Option<i64>);

    #[test]
    fn p2_ui_poll_pipeline_concurrent_no_deadlock_and_monotonic_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.0.join("secrets.json"));
        store.set_for_key("k1", "default", "sk-p2-a-11111").unwrap();
        store.set_for_key("k1", "k2", "sk-p2-b-22222").unwrap();
        let secrets = Arc::new(Mutex::new(store));
        let keys = vec![
            EntryKeyMeta {
                id: "default".to_string(),
                label: "A".to_string(),
                enabled: true,
                priority: 0,
            },
            EntryKeyMeta {
                id: "k2".to_string(),
                label: "B".to_string(),
                enabled: true,
                priority: 1,
            },
        ];
        let route = make_route(keys);
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let rounds: Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>> =
            Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let cache: Arc<std::sync::Mutex<std::collections::HashMap<String, RouteBalance>>> =
            Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let log: Arc<Mutex<Vec<RoundLogEntry>>> = Arc::new(Mutex::new(Vec::new()));
        let counter = Arc::new(AtomicUsize::new(0));

        let mut joins = Vec::new();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        for worker in 0..4usize {
            let (r_c, s_c, p_c, rd_c, c_c, lg_c, cnt_c) = (
                route.clone(),
                secrets.clone(),
                pool.clone(),
                rounds.clone(),
                cache.clone(),
                log.clone(),
                counter.clone(),
            );
            let (tx, rx) = std::sync::mpsc::channel();
            let done_c = done_tx.clone();
            let h = std::thread::spawn(move || {
                let fetch = move |_: &str, _auth: &str| -> Result<serde_json::Value, String> {
                    let n = cnt_c.fetch_add(1, Ordering::SeqCst);
                    if n % 7 == 0 {
                        std::thread::yield_now();
                    }
                    let pct = ((worker * 13 + n * 3) % 80) as i64;
                    Ok(glm_5h_body(pct, Some(now_ms() + 3_600_000)))
                };
                for _ in 0..20 {
                    let outcome = poll_route_snapshot_with_outcome(&r_c, &s_c, &p_c, &fetch);
                    let (ret, _) = apply_poll_outcome_locked(&rd_c, &c_c, &r_c.name, &outcome);
                    lg_c.lock().unwrap().push((
                        outcome.round_id,
                        outcome.accepted,
                        pct_of_rb(&ret),
                    ));
                }
                let _ = tx.send(());
                let _ = done_c.send(());
            });
            joins.push((h, rx));
        }
        // 模拟 get_balances 只读 balance_rows 锁的并发读者。
        for _ in 0..2 {
            let c_c = cache.clone();
            let done_c = done_tx.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let h = std::thread::spawn(move || {
                for _ in 0..100 {
                    let _snapshot = c_c.lock().unwrap().clone();
                    std::thread::yield_now();
                }
                let _ = tx.send(());
                let _ = done_c.send(());
            });
            joins.push((h, rx));
        }
        drop(done_tx);
        // 有界等待全部线程完成：若锁序死锁会在超时处明确失败而非永久挂死。
        for (h, rx) in joins {
            rx.recv_timeout(Duration::from_secs(20))
                .expect("poll/cache 并发不得在锁上死锁");
            h.join().unwrap();
        }
        drop(done_rx);

        let entries = log.lock().unwrap();
        let (max_round, _, _) = entries
            .iter()
            .filter(|(_, acc, _)| *acc)
            .max_by_key(|(rid, _, _)| *rid)
            .copied()
            .expect("至少有一条 accepted 轮次");
        let expected_pct = entries
            .iter()
            .find(|(rid, acc, _)| *acc && *rid == max_round)
            .and_then(|(_, _, pct)| *pct);
        assert_eq!(rounds.lock().unwrap().get("k1").copied(), Some(max_round));
        assert_eq!(
            pct_of_rb(&cache.lock().unwrap()["k1"]),
            expected_pct,
            "全部写回完成后 UI 缓存必须等于最高已采纳轮次的值"
        );
        let pool_pct = five_h_pct(&pool, "k1", "default");
        assert_eq!(
            pool_pct, expected_pct,
            "pool 已发布快照的 default pct 与 UI 缓存 final 值一致"
        );
        // 同时验证 pool 快照 default pct 与缓存展示的 5h 行一致。
        assert_eq!(pct_of_rb(&cache.lock().unwrap()["k1"]), pool_pct);
    }
    #[test]
    fn ds_balance_poll_populates_structured_balance_and_preserves_on_failure() {
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        store
            .set_for_key("ds", "default", "sk-ds-default-1")
            .unwrap();
        store.set_for_key("ds", "k2", "sk-ds-two-2222").unwrap();
        let secrets = Mutex::new(store);

        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            "ds".to_string(),
            halcyon_core::config::UpstreamEntry {
                display_name: "DS".to_string(),
                enabled: true,
                preset: Some(Preset::DeepSeek),
                upstream: "https://api.deepseek.com/v1".to_string(),
                models: vec![EntryModel {
                    id: "deepseek-chat".to_string(),
                    ..Default::default()
                }],
                keys: Some(vec![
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
                ]),
                balance: Some(BalanceCfg {
                    url: Some("https://api.deepseek.com/user/balance".to_string()),
                    template: Some("deepseek".to_string()),
                    custom: None,
                }),
                ..Default::default()
            },
        );
        let resolved = halcyon_core::config::ResolvedConfig::try_from(Config {
            entries,
            ..Default::default()
        })
        .unwrap();
        let route = resolved.routes.into_iter().next().unwrap();
        let pool = halcyon_core::key_pool::KeyPoolState::shared();

        let fetch_ok = |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
            if auth == "Bearer sk-ds-default-1" {
                Ok(
                    serde_json::json!({"is_available": true, "balance_infos": [{"currency": "CNY", "total_balance": "42.75"}]}),
                )
            } else {
                Ok(
                    serde_json::json!({"is_available": true, "balance_infos": [{"currency": "CNY", "total_balance": "120.00"}]}),
                )
            }
        };
        let top = poll_route_snapshot(&route, &secrets, &pool, &fetch_ok);
        assert_eq!(top.status, "ok");
        {
            let p = pool.lock().unwrap();
            let b1 = p
                .snapshot("ds", "default")
                .unwrap()
                .balance
                .clone()
                .unwrap();
            assert_eq!(b1.amount, 42.75);
            assert_eq!(b1.currency, "CNY");
            assert_eq!(b1.available, Some(true));
            let b2 = p.snapshot("ds", "k2").unwrap().balance.clone().unwrap();
            assert_eq!(b2.amount, 120.0);
        }

        // 暂时失败轮询：保留上次已知余额。
        let fetch_err = |_url: &str, _auth: &str| -> Result<serde_json::Value, String> {
            Err("mock network timeout".to_string())
        };
        poll_route_snapshot(&route, &secrets, &pool, &fetch_err);
        {
            let p = pool.lock().unwrap();
            assert_eq!(
                p.snapshot("ds", "default")
                    .unwrap()
                    .balance
                    .as_ref()
                    .map(|b| b.amount),
                Some(42.75)
            );
            assert_eq!(
                p.snapshot("ds", "k2")
                    .unwrap()
                    .balance
                    .as_ref()
                    .map(|b| b.amount),
                Some(120.0)
            );
        }

        // 新一轮成功查询明确 is_available=false / 余额 0：结构化字段同步更新。
        let fetch_zero = |_url: &str, _auth: &str| -> Result<serde_json::Value, String> {
            Ok(
                serde_json::json!({"is_available": false, "balance_infos": [{"currency": "CNY", "total_balance": "0.00"}]}),
            )
        };
        poll_route_snapshot(&route, &secrets, &pool, &fetch_zero);
        {
            let p = pool.lock().unwrap();
            let b1 = p
                .snapshot("ds", "default")
                .unwrap()
                .balance
                .clone()
                .unwrap();
            assert_eq!(b1.amount, 0.0);
            assert_eq!(b1.available, Some(false));
        }
    }
}
