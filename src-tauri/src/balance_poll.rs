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
        Some(auth) => match run_with_fetch_limit(|| fetch(&query.url, &auth)) {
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

/// 全局网络查询并发上限（后台 + 手动合并计算，避免上游限流）。
const MAX_GLOBAL_FETCHES: usize = 4;
/// 单入口内并发查询 Key 的 worker 数上限（work-stealing 拉取，结果按原 Key 顺序回填）。
const ENTRY_KEY_WORKERS: usize = 2;
/// 后台多入口刷新并行入口数上限（手动 single-flight 复用同入口在途任务）。
const BG_ENTRY_WORKERS: usize = 2;

static LIVE_KEY_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static LIVE_ENTRY_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct LiveWorkerGuard(&'static std::sync::atomic::AtomicUsize);
impl Drop for LiveWorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}
fn track_live_worker(counter: &'static std::sync::atomic::AtomicUsize) -> LiveWorkerGuard {
    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    LiveWorkerGuard(counter)
}

struct FetchLimiter {
    active: std::sync::Mutex<usize>,
    cv: std::sync::Condvar,
}
static FETCH_LIMITER: std::sync::LazyLock<FetchLimiter> =
    std::sync::LazyLock::new(|| FetchLimiter {
        active: std::sync::Mutex::new(0),
        cv: std::sync::Condvar::new(),
    });

thread_local! {
    static FETCH_REENTRANT_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

struct FetchDepthGuard;
impl Drop for FetchDepthGuard {
    fn drop(&mut self) {
        FETCH_REENTRANT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

struct FetchPermitGuard;
impl Drop for FetchPermitGuard {
    fn drop(&mut self) {
        let mut active = FETCH_LIMITER
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        FETCH_LIMITER.cv.notify_one();
        FETCH_REENTRANT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// 在全局并发上限内执行单次网络 `fetch`（不覆盖 JSON 解析）。
/// 同线程重入（如测试在 `fetch` 回调内同步嵌套调用）直接借用当前许可，杜绝许可重入死锁；
/// RAII 许可守卫保证 panic unwind 也释放许可与线程深度。
fn run_with_fetch_limit<R>(f: impl FnOnce() -> R) -> R {
    let depth = FETCH_REENTRANT_DEPTH.with(|d| d.get());
    if depth > 0 {
        FETCH_REENTRANT_DEPTH.with(|d| d.set(depth + 1));
        let _depth_guard = FetchDepthGuard;
        return f();
    }
    {
        let mut active = FETCH_LIMITER
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while *active >= MAX_GLOBAL_FETCHES {
            active = FETCH_LIMITER
                .cv
                .wait(active)
                .unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
    }
    FETCH_REENTRANT_DEPTH.with(|d| d.set(1));
    let _permit = FetchPermitGuard;
    f()
}

struct FlightSlot {
    result: std::sync::Mutex<Option<RouteBalance>>,
    cv: std::sync::Condvar,
}

/// 单入口 single-flight 协调器：按 (entry, 查询/配置与凭据代次签名) 复用同一在途任务。
/// 槽位只在任务进行期间存在于 map，完成/异常收尾时移除（有界，不残留增长）。
pub(crate) struct EntryFlightGroup {
    slots: std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<FlightSlot>>>,
}

impl Default for EntryFlightGroup {
    fn default() -> Self {
        Self {
            slots: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl EntryFlightGroup {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

/// 同入口只有查询配置、启用 Key 集合与凭据代次均一致时才复用在途任务；换凭据/配置另起独立 flight，
/// 旧 flight 的写回由既有 `round_id` 与逐槽 `generation` 双重拒绝。
fn flight_signature(
    route: &halcyon_core::config::Route,
    key_pool: &halcyon_core::key_pool::SharedKeyPool,
) -> String {
    use std::hash::{Hash, Hasher};
    let query = balance::resolve_query(route);
    let provider = balance::route_provider(route);
    let query_tag = query
        .as_ref()
        .map(|q| halcyon_core::key_pool::query_descriptor_tag(q, provider))
        .unwrap_or_else(|| "no-query".to_string());
    let key_gens: Vec<(String, u64)> = {
        let pool = key_pool.lock().unwrap_or_else(|e| e.into_inner());
        halcyon_core::key_pool::effective_keys_for_route(route)
            .iter()
            .filter(|km| km.enabled)
            .map(|km| (km.id.clone(), pool.key_generation(&route.name, &km.id)))
            .collect()
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&query_tag, format!("{provider:?}"), &key_gens).hash(&mut h);
    format!("{:016x}", h.finish())
}

static APP_FLIGHTS: std::sync::OnceLock<EntryFlightGroup> = std::sync::OnceLock::new();

fn app_flights() -> &'static EntryFlightGroup {
    APP_FLIGHTS.get_or_init(EntryFlightGroup::new)
}

/// Leader 的 RAII 收尾守卫：正常或 panic unwind 都从 map 移除本 flight（只删自己指针对应的槽），
/// 写入共享结果并唤醒全部等待者；map 锁与 slot 锁严格串行不嵌套。
struct LeaderFlightGuard<'a> {
    group: &'a EntryFlightGroup,
    map_key: String,
    slot: std::sync::Arc<FlightSlot>,
    result: Option<RouteBalance>,
}

impl Drop for LeaderFlightGuard<'_> {
    fn drop(&mut self) {
        {
            let mut map = self.group.slots.lock().unwrap_or_else(|e| e.into_inner());
            if map
                .get(&self.map_key)
                .is_some_and(|cur| std::sync::Arc::ptr_eq(cur, &self.slot))
            {
                map.remove(&self.map_key);
            }
        }
        let out = self.result.clone().unwrap_or_else(|| RouteBalance {
            rows: Vec::new(),
            status: "查询失败：轮询任务异常中断".to_string(),
            raw: None,
            fetched_at_ms: None,
        });
        {
            let mut r = self.slot.result.lock().unwrap_or_else(|e| e.into_inner());
            *r = Some(out);
        }
        self.slot.cv.notify_all();
    }
}

/// 单入口刷新的无 Tauri 依赖核心（供后台、手动刷新与单元测试共用同一事实路径）。
/// 同入口同签名只由领先者执行一次网络查询与池提交，领先者 emit 一次，等待者共享结果不重复 emit；
/// 不同入口或不同签名各自独立推进，互不等锁。
#[allow(clippy::too_many_arguments)]
pub(crate) fn poll_entry_with_deps(
    flights: &EntryFlightGroup,
    route: &halcyon_core::config::Route,
    secrets: &std::sync::Mutex<halcyon_core::secrets::SecretsStore>,
    key_pool: &halcyon_core::key_pool::SharedKeyPool,
    rounds: &std::sync::Mutex<std::collections::HashMap<String, u64>>,
    cache: &std::sync::Mutex<std::collections::HashMap<String, RouteBalance>>,
    fetch: &(dyn Fn(&str, &str) -> Result<serde_json::Value, String> + Send + Sync),
    on_updated: &(dyn Fn(&str) + Send + Sync),
) -> RouteBalance {
    let map_key = format!("{}\u{1f}{}", route.name, flight_signature(route, key_pool));
    enum FlightRole {
        Leader(std::sync::Arc<FlightSlot>),
        Follower(std::sync::Arc<FlightSlot>),
    }
    let role = {
        let mut map = flights.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cur) = map.get(&map_key) {
            FlightRole::Follower(cur.clone())
        } else {
            let slot = std::sync::Arc::new(FlightSlot {
                result: std::sync::Mutex::new(None),
                cv: std::sync::Condvar::new(),
            });
            map.insert(map_key.clone(), slot.clone());
            FlightRole::Leader(slot)
        }
    };
    let slot = match role {
        FlightRole::Follower(follower_slot) => {
            let mut r = follower_slot
                .result
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while r.is_none() {
                r = follower_slot.cv.wait(r).unwrap_or_else(|e| e.into_inner());
            }
            return r.clone().unwrap_or_else(|| RouteBalance {
                rows: Vec::new(),
                status: "查询失败：轮询结果缺失".to_string(),
                raw: None,
                fetched_at_ms: None,
            });
        }
        FlightRole::Leader(slot) => slot,
    };
    let mut leader = LeaderFlightGuard {
        group: flights,
        map_key,
        slot,
        result: None,
    };
    let outcome = poll_route_snapshot_with_outcome(route, secrets, key_pool, fetch);
    let (result, updated) = apply_poll_outcome_locked(rounds, cache, &route.name, &outcome);
    if updated {
        on_updated(&route.name);
    }
    leader.result = Some(result.clone());
    drop(leader);
    result
}

/// 多入口刷新（后台轮询使用）：≤2 个入口 lane 并行拉取启用入口，入口间 single-flight 独立；
/// 单个入口异常被隔离不影响其余入口；全部 worker 为 scoped 线程，返回前全部 join。
#[allow(clippy::too_many_arguments)]
pub(crate) fn poll_routes_with_deps(
    flights: &EntryFlightGroup,
    routes: &[halcyon_core::config::Route],
    secrets: &std::sync::Mutex<halcyon_core::secrets::SecretsStore>,
    key_pool: &halcyon_core::key_pool::SharedKeyPool,
    rounds: &std::sync::Mutex<std::collections::HashMap<String, u64>>,
    cache: &std::sync::Mutex<std::collections::HashMap<String, RouteBalance>>,
    fetch: &(dyn Fn(&str, &str) -> Result<serde_json::Value, String> + Send + Sync),
    on_updated: &(dyn Fn(&str) + Send + Sync),
) {
    let enabled: Vec<&halcyon_core::config::Route> = routes.iter().filter(|r| r.enabled).collect();
    if enabled.is_empty() {
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        let mut handles = Vec::new();
        for _ in 0..BG_ENTRY_WORKERS.min(enabled.len()) {
            let next_ref = &next;
            let enabled_ref = &enabled;
            handles.push(s.spawn(move || {
                let _live = track_live_worker(&LIVE_ENTRY_WORKERS);
                loop {
                    let idx = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= enabled_ref.len() {
                        break;
                    }
                    let route = enabled_ref[idx];
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        poll_entry_with_deps(
                            flights, route, secrets, key_pool, rounds, cache, fetch, on_updated,
                        );
                    }));
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    });
}

/// 查单个入口下全部启用 Key 的余额/额度并写入共享快照缓存，同时更新旧 `balance_rows`。
/// 若入口不存在或未启用，返回 `None`。UI 与代理路由共读同一缓存快照。
pub fn poll_entry(app: &AppHandle, entry_key: &str) -> Option<RouteBalance> {
    let state = app.state::<ShimState>();
    let route = {
        let routes = state.routes.lock().unwrap();
        routes
            .iter()
            .find(|r| r.name == entry_key && r.enabled)
            .cloned()
    }?;
    Some(poll_entry_with_deps(
        app_flights(),
        &route,
        &state.secrets,
        &state.key_pool,
        &state.balance_rounds,
        &state.balance_rows,
        &|url, auth| balance::fetch_json(url, auth),
        &|name| {
            let _ = app.emit("balance-updated", serde_json::json!({ "entry_key": name }));
        },
    ))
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
    fetch: &(dyn Fn(&str, &str) -> Result<serde_json::Value, String> + Send + Sync),
) -> RouteBalance {
    poll_route_snapshot_with_outcome(route, secrets, key_pool, fetch).balance
}

/// 轮询核心（可注入 mock 取数函数测试，不依赖 Tauri AppHandle）：
/// 网络在锁外由 ≤2 个 Key worker 并发获取，整轮仍在单次池锁内按入口 `round_id` 与逐槽凭据代次双重条件原子提交。
pub(crate) fn poll_route_snapshot_with_outcome(
    route: &halcyon_core::config::Route,
    secrets: &std::sync::Mutex<halcyon_core::secrets::SecretsStore>,
    key_pool: &halcyon_core::key_pool::SharedKeyPool,
    fetch: &(dyn Fn(&str, &str) -> Result<serde_json::Value, String> + Send + Sync),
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
    struct KeyJob {
        km: halcyon_core::config::EntryKeyMeta,
        gen_at_start: u64,
        write_to_pool: bool,
        query_tag: Option<String>,
        secret: Option<String>,
    }
    // 锁内只做纯内存准备（代次与密钥快照读取），释放锁后才进入网络查询。
    let jobs: Vec<KeyJob> = {
        let enabled: Vec<_> = keys_meta.iter().filter(|km| km.enabled).cloned().collect();
        let gens: Vec<u64> = {
            let pool = key_pool.lock().unwrap();
            enabled
                .iter()
                .map(|km| pool.key_generation(&route.name, &km.id))
                .collect()
        };
        let secrets_guard = secrets.lock().unwrap();
        enabled
            .into_iter()
            .zip(gens)
            .map(|(km, gen_at_start)| {
                let secret = secrets_guard
                    .get_plaintext_for_key(&route.name, &km.id)
                    .ok()
                    .flatten();
                let secret_configured = secret.as_deref().is_some_and(|s| !s.trim().is_empty());
                KeyJob {
                    km,
                    gen_at_start,
                    write_to_pool: query.is_some() && secret_configured,
                    query_tag: query
                        .as_ref()
                        .map(|q| halcyon_core::key_pool::query_descriptor_tag(q, provider)),
                    secret,
                }
            })
            .collect()
    };

    type KeyFetchResult = (RouteBalance, Option<balance::BalanceInfo>);
    let failed_result = || -> KeyFetchResult {
        (
            RouteBalance {
                rows: Vec::new(),
                status: "查询失败：查询任务异常".to_string(),
                raw: None,
                fetched_at_ms: None,
            },
            None,
        )
    };
    let mut ordered: Vec<Option<KeyFetchResult>> = Vec::new();
    ordered.resize_with(jobs.len(), || None);
    if !jobs.is_empty() {
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let query_ref = &query;
        let collected: Vec<Vec<(usize, KeyFetchResult)>> = std::thread::scope(|s| {
            let mut handles = Vec::new();
            for _ in 0..ENTRY_KEY_WORKERS.min(jobs.len()) {
                let next_ref = &next_idx;
                let jobs_ref = &jobs;
                handles.push(s.spawn(move || {
                    let _live = track_live_worker(&LIVE_KEY_WORKERS);
                    let mut out: Vec<(usize, KeyFetchResult)> = Vec::new();
                    loop {
                        let idx = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= jobs_ref.len() {
                            break;
                        }
                        let job = &jobs_ref[idx];
                        let pair = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            query_one_key_with_fetch(query_ref.as_ref(), job.secret.clone(), fetch)
                        }))
                        .unwrap_or_else(|_| failed_result());
                        out.push((idx, pair));
                    }
                    out
                }));
            }
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        for mut part in collected {
            for (idx, pair) in part.drain(..) {
                if let Some(slot) = ordered.get_mut(idx) {
                    *slot = Some(pair);
                }
            }
        }
    }
    let mut fetched: Vec<KeyPollItem> = Vec::with_capacity(jobs.len());
    for (idx, job) in jobs.into_iter().enumerate() {
        let (res, balance_info) = ordered[idx].take().unwrap_or_else(failed_result);
        fetched.push(KeyPollItem {
            km: job.km,
            gen_at_start: job.gen_at_start,
            write_to_pool: job.write_to_pool,
            query_tag: job.query_tag,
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
    let state = app.state::<ShimState>();
    poll_routes_with_deps(
        app_flights(),
        &routes,
        &state.secrets,
        &state.key_pool,
        &state.balance_rounds,
        &state.balance_rows,
        &|url, auth| balance::fetch_json(url, auth),
        &|name| {
            let _ = app.emit("balance-updated", serde_json::json!({ "entry_key": name }));
        },
    );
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
    struct OptActiveGuard {
        cur: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Drop for OptActiveGuard {
        fn drop(&mut self) {
            self.cur.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn opt_enter(
        cur: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
        peak: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> OptActiveGuard {
        let now = cur.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
        OptActiveGuard { cur: cur.clone() }
    }

    struct OptMapGuard {
        map: std::sync::Arc<Mutex<std::collections::HashMap<String, usize>>>,
        key: String,
    }
    impl Drop for OptMapGuard {
        fn drop(&mut self) {
            if let Some(v) = self.map.lock().unwrap().get_mut(&self.key) {
                *v = v.saturating_sub(1);
            }
        }
    }
    fn opt_enter_map(
        map: &std::sync::Arc<Mutex<std::collections::HashMap<String, usize>>>,
        peak: &std::sync::Arc<Mutex<std::collections::HashMap<String, usize>>>,
        entry: &str,
    ) -> OptMapGuard {
        let cur_now = {
            let mut m = map.lock().unwrap();
            let v = m.entry(entry.to_string()).or_insert(0);
            *v += 1;
            *v
        };
        {
            let mut p = peak.lock().unwrap();
            let pv = p.entry(entry.to_string()).or_insert(0);
            if cur_now > *pv {
                *pv = cur_now;
            }
        }
        OptMapGuard {
            map: map.clone(),
            key: entry.to_string(),
        }
    }

    struct OptBoundedGate {
        st: std::sync::Mutex<(usize, bool)>,
        cv: std::sync::Condvar,
    }
    impl OptBoundedGate {
        fn new() -> Self {
            Self {
                st: std::sync::Mutex::new((0, false)),
                cv: std::sync::Condvar::new(),
            }
        }
        fn enter(&self) {
            let mut g = self.st.lock().unwrap_or_else(|e| e.into_inner());
            g.0 += 1;
            self.cv.notify_all();
        }
        fn wait_for(&self, n: usize, timeout: Duration) -> bool {
            let g = self.st.lock().unwrap_or_else(|e| e.into_inner());
            let (g, _) = self
                .cv
                .wait_timeout_while(g, timeout, |s| s.0 < n && !s.1)
                .unwrap_or_else(|e| e.into_inner());
            g.0 >= n
        }
        fn wait_released(&self, timeout: Duration) -> bool {
            let g = self.st.lock().unwrap_or_else(|e| e.into_inner());
            let (g, _) = self
                .cv
                .wait_timeout_while(g, timeout, |s| !s.1)
                .unwrap_or_else(|e| e.into_inner());
            g.1
        }
        fn release(&self) {
            let mut g = self.st.lock().unwrap_or_else(|e| e.into_inner());
            g.1 = true;
            self.cv.notify_all();
        }
    }

    fn opt_route(
        entry: &str,
        keys: Vec<EntryKeyMeta>,
        store: &mut halcyon_core::secrets::SecretsStore,
    ) -> halcyon_core::config::Route {
        let mut entries = std::collections::BTreeMap::new();
        for k in &keys {
            store
                .set_for_key(entry, &k.id, &format!("sk-{entry}-{}-token", k.id))
                .unwrap();
        }
        entries.insert(
            entry.to_string(),
            UpstreamEntry {
                display_name: entry.to_string(),
                enabled: true,
                preset: Some(Preset::Glm),
                upstream: "http://127.0.0.1:1/api".to_string(),
                models: vec![EntryModel {
                    id: "glm-x".to_string(),
                    ..Default::default()
                }],
                keys: Some(keys),
                balance: Some(BalanceCfg {
                    url: Some(format!("http://127.0.0.1:1/{entry}/usage")),
                    template: Some("glm".to_string()),
                    custom: None,
                }),
                ..Default::default()
            },
        );
        halcyon_core::config::ResolvedConfig::try_from(Config {
            entries,
            ..Default::default()
        })
        .unwrap()
        .routes
        .into_iter()
        .next()
        .unwrap()
    }

    fn opt_keys(ids: &[&str]) -> Vec<EntryKeyMeta> {
        ids.iter()
            .enumerate()
            .map(|(i, id)| EntryKeyMeta {
                id: id.to_string(),
                label: id.to_string(),
                enabled: true,
                priority: i as i64,
            })
            .collect()
    }

    #[test]
    fn refresh_opt_keys_concurrent_barrier_peak_le2_and_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let route = opt_route("k1", opt_keys(&["default", "k2", "k3", "k4"]), &mut store);
        let secrets = Arc::new(Mutex::new(store));
        let pool = halcyon_core::key_pool::KeyPoolState::shared();

        let gate = Arc::new(OptBoundedGate::new());
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let overlap_hits = Arc::new(AtomicUsize::new(0));

        let (g_c, a_c, p_c, o_c) = (
            gate.clone(),
            active.clone(),
            peak.clone(),
            overlap_hits.clone(),
        );
        let fetch = move |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
            let _guard = opt_enter(&a_c, &p_c);
            if auth.contains("-default-token") || auth.contains("-k2-token") {
                g_c.enter();
                let both = g_c.wait_for(2, Duration::from_secs(2));
                if both {
                    o_c.fetch_add(1, Ordering::SeqCst);
                }
            } else {
                std::thread::sleep(Duration::from_millis(15));
            }
            let pct = if auth.contains("-default-token") {
                11
            } else if auth.contains("-k2-token") {
                22
            } else if auth.contains("-k3-token") {
                33
            } else {
                44
            };
            Ok(glm_5h_body(pct, Some(now_ms() + 3_600_000)))
        };

        let _ = poll_route_snapshot_with_outcome(&route, &secrets, &pool, &fetch);
        assert_eq!(
            overlap_hits.load(Ordering::SeqCst),
            2,
            "屏障证明 default 与 k2 两个 Key 查询确有并发重叠（非串行超时）"
        );
        assert_eq!(
            peak.load(Ordering::SeqCst),
            2,
            "同入口并发峰值必须恰为 2（≥2 且 ≤2）"
        );
        assert_eq!(five_h_pct(&pool, "k1", "default"), Some(11));
        assert_eq!(five_h_pct(&pool, "k1", "k2"), Some(22));
        assert_eq!(five_h_pct(&pool, "k1", "k3"), Some(33));
        assert_eq!(five_h_pct(&pool, "k1", "k4"), Some(44));
    }

    #[test]
    fn refresh_opt_top_balance_keeps_original_config_order() {
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let mut keys = opt_keys(&["default", "k2", "k3"]);
        keys[0].enabled = false;
        let route = opt_route("k1", keys, &mut store);
        let secrets = Arc::new(Mutex::new(store));
        let pool = halcyon_core::key_pool::KeyPoolState::shared();

        let fetch = |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
            if auth.contains("-k2-token") {
                std::thread::sleep(Duration::from_millis(40));
                Ok(glm_5h_body(22, Some(now_ms() + 3_600_000)))
            } else {
                Ok(glm_5h_body(33, Some(now_ms() + 3_600_000)))
            }
        };
        let outcome = poll_route_snapshot_with_outcome(&route, &secrets, &pool, &fetch);
        let pct = outcome
            .balance
            .rows
            .iter()
            .find(|r| r.label == "5h 额度")
            .and_then(|r| r.pct);
        assert_eq!(
            pct,
            Some(22),
            "结果顺序必须保持原配置启用 Key 顺序（k2 在前），不能按完成先后重排"
        );
        assert_eq!(five_h_pct(&pool, "k1", "k2"), Some(22));
        assert_eq!(five_h_pct(&pool, "k1", "k3"), Some(33));
        assert!(pool.lock().unwrap().snapshot("k1", "default").is_none());
    }
    #[test]
    fn refresh_opt_global_cap_le4_and_entry_peak_le2_mixed_background_manual() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let bg_names = ["bg1", "bg2", "bg3", "bg4", "bg5"];
        let m_names = ["m1", "m2", "m3", "m4"];
        let mut all_routes = Vec::new();
        for n in bg_names.iter().chain(m_names.iter()) {
            all_routes.push(opt_route(n, opt_keys(&["default", "k2", "k3"]), &mut store));
        }
        let bg_routes: Vec<halcyon_core::config::Route> = all_routes[..5].to_vec();
        let secrets = Arc::new(Mutex::new(store));
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let rounds = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cache = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let flights = Arc::new(EntryFlightGroup::new());

        let global_cur = Arc::new(AtomicUsize::new(0));
        let global_peak = Arc::new(AtomicUsize::new(0));
        let entry_cur = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let entry_peak = Arc::new(Mutex::new(std::collections::HashMap::new()));

        let (gc, gp, ec, ep) = (
            global_cur.clone(),
            global_peak.clone(),
            entry_cur.clone(),
            entry_peak.clone(),
        );
        let fetch = Arc::new(
            move |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
                let _gg = opt_enter(&gc, &gp);
                let entry = auth
                    .strip_prefix("Bearer sk-")
                    .and_then(|s| s.split('-').next())
                    .unwrap_or("")
                    .to_string();
                let _eg = opt_enter_map(&ec, &ep, &entry);
                std::thread::sleep(Duration::from_millis(6));
                Ok(glm_5h_body(20, Some(now_ms() + 3_600_000)))
            },
        );
        let on_updated = |_name: &str| {};

        let (done_tx, done_rx) = std::sync::mpsc::channel::<&'static str>();
        let mut handles = Vec::new();
        for tag in ["bgA", "bgB"] {
            let (f_c, r_c, s_c, p_c, rd_c, ca_c) = (
                flights.clone(),
                bg_routes.clone(),
                secrets.clone(),
                pool.clone(),
                rounds.clone(),
                cache.clone(),
            );
            let fetch_c = fetch.clone();
            let done_c = done_tx.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..4 {
                    poll_routes_with_deps(
                        &f_c,
                        &r_c,
                        &s_c,
                        &p_c,
                        &rd_c,
                        &ca_c,
                        &*fetch_c,
                        &on_updated,
                    );
                }
                let _ = done_c.send(tag);
            }));
        }
        for n in m_names {
            let r_c = all_routes.iter().find(|r| r.name == n).unwrap().clone();
            let (f_c, s_c, p_c, rd_c, ca_c) = (
                flights.clone(),
                secrets.clone(),
                pool.clone(),
                rounds.clone(),
                cache.clone(),
            );
            let fetch_c = fetch.clone();
            let done_c = done_tx.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..5 {
                    poll_entry_with_deps(
                        &f_c,
                        &r_c,
                        &s_c,
                        &p_c,
                        &rd_c,
                        &ca_c,
                        &*fetch_c,
                        &on_updated,
                    );
                }
                let _ = done_c.send("manual");
            }));
        }
        drop(done_tx);
        for _ in 0..6 {
            done_rx
                .recv_timeout(Duration::from_secs(20))
                .expect("混合后台/手动刷新必须在有界时间内完成（不死锁）");
        }
        for h in handles {
            h.join().unwrap();
        }

        let gp = global_peak.load(Ordering::SeqCst);
        assert!(gp >= 2, "确有并发请求发生（peak={gp}）");
        assert!(gp <= 4, "后台+手动全局并发峰值必须 ≤4，实际 {gp}");
        let ep = entry_peak.lock().unwrap();
        for n in bg_names.iter().chain(m_names.iter()) {
            let pk = ep.get(*n).copied().unwrap_or(0);
            assert!(pk > 0, "入口 {n} 应被查询到");
            assert!(pk <= 2, "入口 {n} Key 查询并发峰值必须 ≤2，实际 {pk}");
        }
        assert_eq!(global_cur.load(Ordering::SeqCst), 0);
        let ca = cache.lock().unwrap();
        for n in bg_names.iter().chain(m_names.iter()) {
            assert!(ca.contains_key(*n), "入口 {n} 结果应写入 UI 缓存");
        }
    }
    #[test]
    fn refresh_opt_single_flight_shares_fetch_emits_once_and_independent_entries() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let r_k1 = opt_route("k1", opt_keys(&["default", "k2"]), &mut store);
        let r_other = opt_route("other", opt_keys(&["default"]), &mut store);
        let secrets = Arc::new(Mutex::new(store));
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let rounds = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cache = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let flights = Arc::new(EntryFlightGroup::new());

        let gate = Arc::new(OptBoundedGate::new());
        let k1_calls = Arc::new(AtomicUsize::new(0));
        let other_calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));

        let (g_c, k_c, o_c, st_c) = (
            gate.clone(),
            k1_calls.clone(),
            other_calls.clone(),
            started_tx.clone(),
        );
        let fetch = move |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
            if auth.contains("sk-k1-") {
                k_c.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = st_c.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                g_c.wait_released(Duration::from_secs(3));
                Ok(glm_5h_body(20, Some(now_ms() + 3_600_000)))
            } else {
                o_c.fetch_add(1, Ordering::SeqCst);
                Ok(glm_5h_body(55, Some(now_ms() + 3_600_000)))
            }
        };

        let (t1_tx, t1_rx) = std::sync::mpsc::channel();
        let (f1, r1c, s1, p1, rd1, ca1, fc1) = (
            flights.clone(),
            r_k1.clone(),
            secrets.clone(),
            pool.clone(),
            rounds.clone(),
            cache.clone(),
            fetch.clone(),
        );
        let em1 = Arc::new(Mutex::new(Vec::<String>::new()));
        let em1_c = em1.clone();
        let h1 = std::thread::spawn(move || {
            let res =
                poll_entry_with_deps(&f1, &r1c, &s1, &p1, &rd1, &ca1, &fc1, &move |n: &str| {
                    em1_c.lock().unwrap().push(n.to_string())
                });
            let _ = t1_tx.send(res);
        });

        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("后台轮询应已进入首个 Key 查询");

        let emits = em1.clone();
        let (t2_tx, t2_rx) = std::sync::mpsc::channel();
        let (f2, r2c, s2, p2, rd2, ca2, fc2) = (
            flights.clone(),
            r_k1.clone(),
            secrets.clone(),
            pool.clone(),
            rounds.clone(),
            cache.clone(),
            fetch.clone(),
        );
        let em2 = em1.clone();
        let h2 = std::thread::spawn(move || {
            let res =
                poll_entry_with_deps(&f2, &r2c, &s2, &p2, &rd2, &ca2, &fc2, &move |n: &str| {
                    em2.lock().unwrap().push(n.to_string())
                });
            let _ = t2_tx.send(res);
        });

        let (t3_tx, t3_rx) = std::sync::mpsc::channel();
        let (f3, r3c, s3, p3, rd3, ca3, fc3) = (
            flights.clone(),
            r_other.clone(),
            secrets.clone(),
            pool.clone(),
            rounds.clone(),
            cache.clone(),
            fetch.clone(),
        );
        let em3 = em1.clone();
        let h3 = std::thread::spawn(move || {
            let res =
                poll_entry_with_deps(&f3, &r3c, &s3, &p3, &rd3, &ca3, &fc3, &move |n: &str| {
                    em3.lock().unwrap().push(n.to_string())
                });
            let _ = t3_tx.send(res);
        });

        let r_other_res = t3_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("不同入口独立推进，不被慢入口拖住");
        h3.join().unwrap();
        assert_eq!(five_h_pct(&pool, "other", "default"), Some(55));
        assert_eq!(
            r_other_res
                .rows
                .iter()
                .find(|r| r.label == "5h 额度")
                .and_then(|r| r.pct),
            Some(55)
        );

        gate.release();
        let res_bg = t1_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("后台轮询完成");
        let res_m = t2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("手动刷新共享后台结果完成");
        h1.join().unwrap();
        h2.join().unwrap();

        assert_eq!(
            k1_calls.load(Ordering::SeqCst),
            2,
            "同入口后台+手动 single-flight 只打一轮 2 个 Key（各 1 次），不得重复打上游"
        );
        assert_eq!(other_calls.load(Ordering::SeqCst), 1, "不同入口绝不误合并");
        assert_eq!(res_bg.rows, res_m.rows);
        assert_eq!(res_bg.status, res_m.status);
        assert_eq!(res_bg.fetched_at_ms, res_m.fetched_at_ms);
        assert_eq!(
            emits.lock().unwrap().iter().filter(|n| *n == "k1").count(),
            1,
            "领先者只 emit 一次"
        );
        assert_eq!(
            emits
                .lock()
                .unwrap()
                .iter()
                .filter(|n| *n == "other")
                .count(),
            1
        );
        assert_eq!(
            rounds.lock().unwrap().get("k1").copied(),
            Some(1),
            "单入口只执行一轮池提交"
        );
    }
    #[test]
    fn refresh_opt_credential_rotation_new_flight_not_blocked_and_old_gen_rejected() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let r_k1 = opt_route("k1", opt_keys(&["default"]), &mut store);
        store.set_for_key("k1", "default", "sk-rot-old").unwrap();
        let secrets = Arc::new(Mutex::new(store));
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let rounds = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cache = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let flights = Arc::new(EntryFlightGroup::new());

        let old_gate = Arc::new(OptBoundedGate::new());
        let old_calls = Arc::new(AtomicUsize::new(0));
        let new_calls = Arc::new(AtomicUsize::new(0));
        let (old_tx, old_rx) = std::sync::mpsc::channel::<()>();
        let old_tx = Arc::new(Mutex::new(Some(old_tx)));

        let (g_c, oc, nc, ot_c) = (
            old_gate.clone(),
            old_calls.clone(),
            new_calls.clone(),
            old_tx.clone(),
        );
        let fetch = move |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
            if auth.contains("sk-rot-old") {
                oc.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = ot_c.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                g_c.wait_released(Duration::from_secs(3));
                Ok(glm_5h_body(33, Some(now_ms() + 3_600_000)))
            } else if auth.contains("sk-rot-new") {
                nc.fetch_add(1, Ordering::SeqCst);
                Ok(glm_5h_body(77, Some(now_ms() + 3_600_000)))
            } else {
                Err("unexpected auth".to_string())
            }
        };

        let (t1_tx, t1_rx) = std::sync::mpsc::channel();
        let (f1, r1c, s1, p1, rd1, ca1, fc1) = (
            flights.clone(),
            r_k1.clone(),
            secrets.clone(),
            pool.clone(),
            rounds.clone(),
            cache.clone(),
            fetch.clone(),
        );
        let h1 = std::thread::spawn(move || {
            let res = poll_entry_with_deps(&f1, &r1c, &s1, &p1, &rd1, &ca1, &fc1, &|_n: &str| {});
            let _ = t1_tx.send(res);
        });
        old_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("旧凭据查询已在途");

        secrets
            .lock()
            .unwrap()
            .set_for_key("k1", "default", "sk-rot-new")
            .unwrap();
        pool.lock().unwrap().invalidate_credential("k1", "default");

        let (t2_tx, t2_rx) = std::sync::mpsc::channel();
        let (f2, r2c, s2, p2, rd2, ca2, fc2) = (
            flights.clone(),
            r_k1.clone(),
            secrets.clone(),
            pool.clone(),
            rounds.clone(),
            cache.clone(),
            fetch.clone(),
        );
        let h2 = std::thread::spawn(move || {
            let res = poll_entry_with_deps(&f2, &r2c, &s2, &p2, &rd2, &ca2, &fc2, &|_n: &str| {});
            let _ = t2_tx.send(res);
        });

        let r_new = t2_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("换凭据后新查询不得复用旧凭据 flight");
        assert_eq!(
            r_new
                .rows
                .iter()
                .find(|r| r.label == "5h 额度")
                .and_then(|r| r.pct),
            Some(77)
        );
        assert_eq!(new_calls.load(Ordering::SeqCst), 1);

        old_gate.release();
        let _ = t1_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("旧 flight 有界收尾");
        h1.join().unwrap();
        h2.join().unwrap();

        assert_eq!(old_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            five_h_pct(&pool, "k1", "default"),
            Some(77),
            "旧代次在途结果不得覆盖新凭据快照"
        );
        let cached_pct = cache.lock().unwrap().get("k1").and_then(|rb| {
            rb.rows
                .iter()
                .find(|r| r.label == "5h 额度")
                .and_then(|r| r.pct)
        });
        assert_eq!(cached_pct, Some(77), "UI balance_rows 不得被旧轮次回退覆盖");
    }
    #[test]
    fn refresh_opt_stress_52_bg_rounds_mixed_failure_peak_bounds_no_leak_no_hang() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let names = ["s1", "s2", "s3", "s4"];
        let mut routes = Vec::new();
        for n in names {
            routes.push(opt_route(n, opt_keys(&["default", "k2", "k3"]), &mut store));
        }
        let secrets = Arc::new(Mutex::new(store));
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let rounds = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cache = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let flights = Arc::new(EntryFlightGroup::new());

        let warm = |_u: &str, _a: &str| -> Result<serde_json::Value, String> {
            Ok(glm_5h_body(30, Some(now_ms() + 3_600_000)))
        };
        for r in &routes {
            poll_route_snapshot(r, &secrets, &pool, &warm);
        }

        let global_cur = Arc::new(AtomicUsize::new(0));
        let global_peak = Arc::new(AtomicUsize::new(0));
        let entry_cur = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let entry_peak = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let seq_counter = Arc::new(AtomicUsize::new(0));

        let (gc, gp, ec, ep, sc) = (
            global_cur.clone(),
            global_peak.clone(),
            entry_cur.clone(),
            entry_peak.clone(),
            seq_counter.clone(),
        );
        type SharedFetch =
            Arc<dyn Fn(&str, &str) -> Result<serde_json::Value, String> + Send + Sync>;
        let fetch: SharedFetch = Arc::new(
            move |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
                let n = sc.fetch_add(1, Ordering::SeqCst);
                let _gg = opt_enter(&gc, &gp);
                let entry = auth
                    .strip_prefix("Bearer sk-")
                    .and_then(|s| s.split('-').next())
                    .unwrap_or("")
                    .to_string();
                let _eg = opt_enter_map(&ec, &ep, &entry);
                if n % 31 == 0 {
                    std::thread::sleep(Duration::from_millis(15));
                } else {
                    std::thread::sleep(Duration::from_millis((n % 4) as u64));
                }
                if n % 5 == 0 {
                    Err("mock timeout".to_string())
                } else {
                    Ok(glm_5h_body(
                        15 + (n % 40) as i64,
                        Some(now_ms() + 3_600_000),
                    ))
                }
            },
        );

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let (flights_r, routes_r, secrets_r, pool_r, rounds_r, cache_r) = (
            flights.clone(),
            routes.clone(),
            secrets.clone(),
            pool.clone(),
            rounds.clone(),
            cache.clone(),
        );
        let runner = std::thread::spawn(move || {
            let (flights, routes, secrets, pool, rounds, cache) =
                (flights_r, routes_r, secrets_r, pool_r, rounds_r, cache_r);
            let (in_tx, in_rx) = std::sync::mpsc::channel::<&'static str>();
            let mut hs = Vec::new();
            for (tag, nrounds) in [("b1", 26usize), ("b2", 26usize)] {
                let (fl, rs, s_c, p_c, rd_c, ca_c) = (
                    flights.clone(),
                    routes.clone(),
                    secrets.clone(),
                    pool.clone(),
                    rounds.clone(),
                    cache.clone(),
                );
                let f_c = fetch.clone();
                let done_c = in_tx.clone();
                hs.push(std::thread::spawn(move || {
                    for _ in 0..nrounds {
                        poll_routes_with_deps(
                            &fl,
                            &rs,
                            &s_c,
                            &p_c,
                            &rd_c,
                            &ca_c,
                            &*f_c,
                            &|_n: &str| {},
                        );
                    }
                    let _ = done_c.send(tag);
                }));
            }
            for (i, (tag, ncalls)) in [("m1", 25usize), ("m2", 25usize)].into_iter().enumerate() {
                let (fl, s_c, p_c, rd_c, ca_c) = (
                    flights.clone(),
                    secrets.clone(),
                    pool.clone(),
                    rounds.clone(),
                    cache.clone(),
                );
                let f_c = fetch.clone();
                let done_c = in_tx.clone();
                let rs = routes.clone();
                hs.push(std::thread::spawn(move || {
                    for c in 0..ncalls {
                        let r = &rs[(i * 7 + c) % rs.len()];
                        poll_entry_with_deps(
                            &fl,
                            r,
                            &s_c,
                            &p_c,
                            &rd_c,
                            &ca_c,
                            &*f_c,
                            &|_n: &str| {},
                        );
                    }
                    let _ = done_c.send(tag);
                }));
            }
            drop(in_tx);
            for _ in 0..4 {
                if in_rx.recv_timeout(Duration::from_secs(25)).is_err() {
                    return;
                }
            }
            for h in hs {
                let _ = h.join();
            }
            let _ = done_tx.send(());
        });

        done_rx
            .recv_timeout(Duration::from_secs(35))
            .expect("压测 ≥50 轮必须在有界时间内全部完成（无死锁/无限等待）");
        runner.join().unwrap();

        let gp = global_peak.load(Ordering::SeqCst);
        assert!(gp >= 2, "压测中确有并发（global_peak={gp}）");
        assert!(gp <= 4, "压测全局并发峰值必须 ≤4，实际 {gp}");
        let ep = entry_peak.lock().unwrap();
        let ec = entry_cur.lock().unwrap();
        for n in names {
            let pk = ep.get(n).copied().unwrap_or(0);
            assert!(
                pk > 0 && pk <= 2,
                "入口 {n} Key 并发峰值必须在 1..=2，实际 {pk}"
            );
            assert_eq!(
                ec.get(n).copied().unwrap_or(0),
                0,
                "压测后入口 {n} 无残留计数"
            );
        }
        assert_eq!(global_cur.load(Ordering::SeqCst), 0);
        assert_eq!(LIVE_KEY_WORKERS.load(Ordering::SeqCst), 0);
        assert_eq!(LIVE_ENTRY_WORKERS.load(Ordering::SeqCst), 0);

        let rd = rounds.lock().unwrap();
        let ca = cache.lock().unwrap();
        let p = pool.lock().unwrap();
        for n in names {
            assert!(rd.get(n).copied().unwrap_or(0) > 0, "入口 {n} 轮次已记录");
            let rows = ca.get(n).map(|rb| rb.rows.clone()).unwrap_or_default();
            assert!(!rows.is_empty(), "入口 {n} UI 缓存有 last-good 行");
            for kid in ["default", "k2", "k3"] {
                let snap = p.snapshot(n, kid).expect("快照存在");
                assert!(
                    !snap.rows.is_empty(),
                    "失败保留 last-good：{n}/{kid} rows 非空"
                );
            }
        }
    }
    #[test]
    fn refresh_opt_panic_key_isolated_and_flight_slots_drained() {
        use std::sync::atomic::AtomicUsize;
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let r = opt_route("pk", opt_keys(&["default", "k2"]), &mut store);
        let secrets = Arc::new(Mutex::new(store));
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let rounds = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cache = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let flights = Arc::new(EntryFlightGroup::new());
        let k2_calls = AtomicUsize::new(0);

        let fetch = |_u: &str, auth: &str| -> Result<serde_json::Value, String> {
            if auth.contains("-default-token") {
                panic!("synthetic panic for key isolation test");
            }
            k2_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(glm_5h_body(64, Some(now_ms() + 3_600_000)))
        };
        let _ = poll_entry_with_deps(
            &flights,
            &r,
            &secrets,
            &pool,
            &rounds,
            &cache,
            &fetch,
            &|_n: &str| {},
        );
        assert_eq!(
            k2_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "default 查询 panic 不拖死同组其它 Key（k2 仍正常执行）"
        );
        assert_eq!(five_h_pct(&pool, "pk", "k2"), Some(64));
        assert!(
            flights.slots.lock().unwrap().is_empty(),
            "flight 完成后槽位从 map 移除，不残留增长"
        );
    }

    #[test]
    #[ignore = "A/B 性能基准：显式运行（约 20 秒）"]
    fn ab_bench_refresh_concurrency_vs_serial_f089816_fixture() {
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let ra = opt_route(
            "bench_a",
            opt_keys(&["default", "k2", "k3", "k4"]),
            &mut store,
        );
        let secrets = Arc::new(Mutex::new(store));
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let fail_now = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_c = fail_now.clone();
        let fetch_a = move |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
            let (ms, ok) = if auth.contains("bench_a-default-") {
                (90u64, true)
            } else if auth.contains("bench_a-k2-") {
                (70, true)
            } else if auth.contains("bench_a-k3-") {
                (110, !fail_c.load(std::sync::atomic::Ordering::SeqCst))
            } else {
                (60, true)
            };
            std::thread::sleep(Duration::from_millis(ms));
            if ok {
                Ok(glm_5h_body(20, Some(now_ms() + 3_600_000)))
            } else {
                Err("mock quota fetch failure".to_string())
            }
        };
        poll_route_snapshot(&ra, &secrets, &pool, &fetch_a);
        fail_now.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut opt_a = Vec::new();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            let _ = poll_route_snapshot_with_outcome(&ra, &secrets, &pool, &fetch_a);
            opt_a.push(t.elapsed().as_millis());
        }
        {
            let p = pool.lock().unwrap();
            let sk3 = p.snapshot("bench_a", "k3").unwrap();
            assert!(sk3.status.contains("失败") && !sk3.rows.is_empty());
        }

        let spec_b: [(&str, [(u64, bool); 3]); 6] = [
            ("be1", [(60, true), (50, true), (40, true)]),
            ("be2", [(150, true), (120, true), (100, true)]),
            ("be3", [(80, true), (60, true), (50, false)]),
            ("be4", [(45, true), (45, true), (45, true)]),
            ("be5", [(110, true), (90, false), (80, true)]),
            ("be6", [(70, true), (60, true), (50, true)]),
        ];
        let mut routes_b = Vec::new();
        for (ename, _) in &spec_b {
            let r = opt_route(
                ename,
                opt_keys(&["default", "k2", "k3"]),
                &mut secrets.lock().unwrap(),
            );
            routes_b.push(r);
        }
        let warm_b = |_u: &str, _a: &str| -> Result<serde_json::Value, String> {
            Ok(glm_5h_body(20, Some(now_ms() + 3_600_000)))
        };
        for r in &routes_b {
            poll_route_snapshot(r, &secrets, &pool, &warm_b);
        }
        let fetch_b = |_url: &str, auth: &str| -> Result<serde_json::Value, String> {
            for (ename, delays) in &spec_b {
                for (ki, kid) in ["default", "k2", "k3"].iter().enumerate() {
                    if auth.contains(&format!("{ename}-{kid}-")) {
                        let (ms, ok) = delays[ki];
                        std::thread::sleep(Duration::from_millis(ms));
                        return if ok {
                            Ok(glm_5h_body(20, Some(now_ms() + 3_600_000)))
                        } else {
                            Err("mock partial failure".to_string())
                        };
                    }
                }
            }
            Err("unexpected auth".to_string())
        };

        // 同进程纯串行参考（相同延时与失败组合，不并发）：用于交叉验证基线。
        let mut serial_a = Vec::new();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            for auth in [
                "Bearer sk-bench_a-default-token",
                "Bearer sk-bench_a-k2-token",
                "Bearer sk-bench_a-k3-token",
                "Bearer sk-bench_a-k4-token",
            ] {
                let _ = fetch_a("", auth);
            }
            serial_a.push(t.elapsed().as_millis());
        }
        let mut serial_b = Vec::new();
        for (ename, _) in &spec_b {
            let _ = ename;
        }
        for _ in 0..5 {
            let t = std::time::Instant::now();
            for (ename, _) in &spec_b {
                for kid in ["default", "k2", "k3"] {
                    let _ = fetch_b("", &format!("Bearer sk-{ename}-{kid}-token"));
                }
            }
            serial_b.push(t.elapsed().as_millis());
        }

        // 生产新多入口编排函数（后台 ≤2 入口 lane + 全局 ≤4 限流 + single-flight）。
        let flights = EntryFlightGroup::new();
        let rounds_b = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cache_b = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let mut opt_b = Vec::new();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            poll_routes_with_deps(
                &flights,
                &routes_b,
                &secrets,
                &pool,
                &rounds_b,
                &cache_b,
                &fetch_b,
                &|_n: &str| {},
            );
            opt_b.push(t.elapsed().as_millis());
        }

        let stats = |mut v: Vec<u128>| -> (Vec<u128>, u128, u128, u128) {
            v.sort();
            (v.clone(), v[2], v[0], v[4])
        };
        let (sa, ma, mina, maxa) = stats(opt_a);
        let (sb, mb, minb, maxb) = stats(opt_b);
        let (ssa, ms_a, _, _) = stats(serial_a);
        let (ssb, ms_b, _, _) = stats(serial_b);
        println!("A_OPT samples_ms={sa:?} median={ma} min={mina} max={maxa} | same-proc serial median={ms_a} samples={ssa:?} | f089816 real median=333 (332..334)");
        println!("B_OPT samples_ms={sb:?} median={mb} min={minb} max={maxb} | same-proc serial median={ms_b} samples={ssb:?} | f089816 real median=1321 (1318..1322)");
        let ratio_a = ma as f64 / 333.0;
        let ratio_b = mb as f64 / 1321.0;
        println!("RATIO_A_VS_F089816={ratio_a:.3} RATIO_B_VS_F089816={ratio_b:.3}");
        assert!(ratio_a <= 0.65, "A 优化后应 ≤65% 基线，实测 {ratio_a:.3}");
        assert!(ratio_b <= 0.65, "B 优化后应 ≤65% 基线，实测 {ratio_b:.3}");
    }
}
