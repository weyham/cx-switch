//! 单入口多 API Key 池：共享额度快照、结构化窗口状态、资格/排序、粘性映射与按窗口冷却。
//!
//! 纪律：
//! - 路由只读取共享快照，绝不自行发起额度查询请求；
//! - `stableId` 只取自请求体真实稳定字段（`prompt_cache_key` / `conversation_id`），
//!   绝不哈希正文、绝不使用 `previous_response_id`；
//! - 不在本模块打印任何密钥或请求正文。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::balance::{BalanceInfo, Provider, QuotaRow};
use crate::config::{EntryKeyMeta, Route};

/// 空闲重选阈值：1800 秒（30 分钟）。
pub const IDLE_RESELECT_MS: i64 = 1800 * 1000;
/// 内存粘性映射上限（超出按最久未使用淘汰）。
pub const MAX_STICKY_MAPPINGS: usize = 4096;
/// 冷却记录上限（防异常流量导致无界增长）。
pub const MAX_COOLDOWN_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum WindowKind {
    #[serde(rename = "5h")]
    FiveHour,
    #[serde(rename = "week")]
    Week,
    #[serde(rename = "month")]
    Month,
    #[serde(rename = "month-code")]
    MonthCode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindowState {
    pub kind: WindowKind,
    pub remaining_ratio: Option<f64>,
    pub reset_at_ms: Option<i64>,
    pub exhausted: bool,
    pub fetched_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct KeyUsageSnapshot {
    pub rows: Vec<QuotaRow>,
    pub windows: Vec<QuotaWindowState>,
    /// 余额制（DeepSeek）的结构化余额证据；仅由成功轮询写入，同查询暂时失败保留上次值，
    /// 绝不从展示文本 `detail` 反推。非余额模式或未查询为 `None`。
    pub balance: Option<BalanceInfo>,
    pub status: String,
    pub fetched_at_ms: Option<i64>,
    pub seq: u64,
    /// 内部查询上下文标签（仅进程内比较，不序列化、不进日志/IPC）。
    pub query_tag: Option<String>,
}

#[derive(Clone, Copy, Debug)]
struct WindowCooldown {
    until_ms: Option<i64>,
    snapshot_seq_at_set: u64,
    set_at_ms: i64,
}

#[derive(Clone, Debug)]
struct StickyMapping {
    key_id: String,
    last_used_at: i64,
    provisional: bool,
}

/// 运行时共享 Key 池状态（Tauri 轮询写快照、IPC 读快照、代理路由读快照与写冷却/粘性映射）。
pub struct KeyPoolState {
    snapshots: HashMap<String, HashMap<String, KeyUsageSnapshot>>,
    cooldowns: HashMap<(String, String, WindowKind), WindowCooldown>,
    mappings: HashMap<String, StickyMapping>,
    seq_counter: u64,
    generations: HashMap<(String, String), u64>,
    poll_rounds: HashMap<String, PollRoundState>,
}

#[derive(Default)]
struct PollRoundState {
    next_round: u64,
    completed_round: u64,
}

pub type SharedKeyPool = Arc<Mutex<KeyPoolState>>;

/// 旧无 `keys` 配置的入口等价于单个 `default` Key 元数据，不修改配置本身。
pub fn effective_keys_for_route(route: &Route) -> Vec<EntryKeyMeta> {
    if !route.keys_explicit {
        vec![EntryKeyMeta {
            id: "default".to_string(),
            label: "默认 Key".to_string(),
            enabled: true,
            priority: 0,
        }]
    } else {
        route.keys.clone()
    }
}

fn row_kind(row: &QuotaRow, provider: Provider) -> Option<WindowKind> {
    if row.label == "月编程额度" || row.label.contains("月编程") {
        return Some(WindowKind::MonthCode);
    }
    if row.window_secs == Some(18_000) || row.label == "5h" || row.label == "5h 额度" {
        return Some(WindowKind::FiveHour);
    }
    if row.window_secs == Some(604_800) || matches!(row.label.as_str(), "周" | "周额度" | "7d")
    {
        if provider == Provider::Kimi {
            return None; // Kimi 不再有周窗口
        }
        return Some(WindowKind::Week);
    }
    if row.window_secs == Some(2_592_000) || matches!(row.label.as_str(), "月" | "月总额度" | "30d")
    {
        return Some(WindowKind::Month);
    }
    None
}

/// 由结构化 `QuotaRow`（`pct` / `window_secs` / `reset_at_ms`）生成窗口状态，绝不解析格式化 reset 文本。
pub fn windows_from_rows(
    rows: &[QuotaRow],
    fetched_at_ms: i64,
    provider: Provider,
) -> Vec<QuotaWindowState> {
    let mut out: Vec<QuotaWindowState> = Vec::new();
    for row in rows {
        let Some(kind) = row_kind(row, provider) else {
            continue;
        };
        if out.iter().any(|w| w.kind == kind) {
            continue;
        }
        let remaining_ratio = row
            .pct
            .map(|p| ((100.0 - p as f64) / 100.0).clamp(0.0, 1.0));
        let exhausted =
            row.pct.is_some_and(|p| p >= 100) || remaining_ratio.is_some_and(|r| r <= 0.0);
        out.push(QuotaWindowState {
            kind,
            remaining_ratio,
            reset_at_ms: row.reset_at_ms,
            exhausted,
            fetched_at_ms,
        });
    }
    out
}

/// 把窗口快照按 `now_ms` 归一：resetAtMs 已过时解除耗尽并视为未知，等待下轮快照确认。
pub fn effective_windows(snap: &KeyUsageSnapshot, now_ms: i64) -> Vec<QuotaWindowState> {
    snap.windows
        .iter()
        .map(|w| {
            let reset_passed = w.reset_at_ms.is_some_and(|r| r <= now_ms);
            QuotaWindowState {
                kind: w.kind,
                remaining_ratio: if reset_passed {
                    None
                } else {
                    w.remaining_ratio
                },
                reset_at_ms: w.reset_at_ms,
                exhausted: if reset_passed { false } else { w.exhausted },
                fetched_at_ms: w.fetched_at_ms,
            }
        })
        .collect()
}

/// 生成查询上下文标签（URL + 解析规则 + 提供商哈希），用于区分同凭据不同查询；不含可展示敏感内容。
pub fn query_descriptor_tag(query: &crate::balance::ResolvedQuery, provider: Provider) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(query.url.as_bytes());
    h.update(format!("{:?}", query.spec).as_bytes());
    h.update(format!("{provider:?}").as_bytes());
    hex::encode(h.finalize())
}

impl Default for KeyPoolState {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyPoolState {
    pub fn new() -> Self {
        Self {
            snapshots: HashMap::new(),
            cooldowns: HashMap::new(),
            mappings: HashMap::new(),
            seq_counter: 0,
            generations: HashMap::new(),
            poll_rounds: HashMap::new(),
        }
    }

    pub fn shared() -> SharedKeyPool {
        Arc::new(Mutex::new(Self::new()))
    }

    /// 凭据/槽位当前代次（初始 0；每次凭据实际变化递增，用于拒绝在途过期轮询写回）。
    pub fn key_generation(&self, entry_key: &str, key_id: &str) -> u64 {
        self.generations
            .get(&(entry_key.to_string(), key_id.to_string()))
            .copied()
            .unwrap_or(0)
    }

    /// 凭据变更（替换/新增/清除）时按 `(entry, key)` 代次失效旧快照与冷却；
    /// 不影响其它 Key 的快照/冷却，也不清空粘性映射与历史 Key 备注。
    pub fn invalidate_credential(&mut self, entry_key: &str, key_id: &str) {
        let gen = self
            .generations
            .entry((entry_key.to_string(), key_id.to_string()))
            .or_insert(0);
        *gen = gen.wrapping_add(1).max(1);
        if let Some(m) = self.snapshots.get_mut(entry_key) {
            m.remove(key_id);
        }
        self.cooldowns
            .retain(|(e, k, _), _| !(e == entry_key && k == key_id));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn put_snapshot(
        &mut self,
        entry_key: &str,
        key_id: &str,
        rows: Vec<QuotaRow>,
        status: String,
        fetched_at_ms: Option<i64>,
        provider: Provider,
        observed_at_ms: i64,
    ) {
        let gen = self.key_generation(entry_key, key_id);
        self.put_snapshot_if_generation(
            entry_key,
            key_id,
            gen,
            rows,
            status,
            fetched_at_ms,
            provider,
            observed_at_ms,
            None,
        );
    }

    /// 仅当槽位当前代次等于轮询发起时捕获的 `expected_generation` 时写入快照；
    /// 过期在途写回直接丢弃并返回 `false`。
    /// 暂时失败（`fetched_at_ms=None`）仅在同一查询上下文时保留上次成功窗口/rows/seq；
    /// 查询目标变化后失败不沿用旧查询窗口。
    #[allow(clippy::too_many_arguments)]
    pub fn put_snapshot_if_generation(
        &mut self,
        entry_key: &str,
        key_id: &str,
        expected_generation: u64,
        rows: Vec<QuotaRow>,
        status: String,
        fetched_at_ms: Option<i64>,
        provider: Provider,
        observed_at_ms: i64,
        query_tag: Option<&str>,
    ) -> bool {
        if self.key_generation(entry_key, key_id) != expected_generation {
            return false;
        }
        // 失败快照（无成功 fetched_at_ms）：同一查询下只更新失败状态，保留上次成功的 rows/windows/fetched_at_ms/seq，
        // 不推进冷却代次 seq；成功空结果走下方正常替换。
        if fetched_at_ms.is_none() {
            if let Some(prev) = self
                .snapshots
                .get_mut(entry_key)
                .and_then(|m| m.get_mut(key_id))
            {
                let same_query = match (prev.query_tag.as_deref(), query_tag) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                };
                if same_query {
                    prev.status = status;
                    return true;
                }
            }
            self.snapshots
                .entry(entry_key.to_string())
                .or_default()
                .insert(
                    key_id.to_string(),
                    KeyUsageSnapshot {
                        rows: Vec::new(),
                        windows: Vec::new(),
                        balance: None,
                        status,
                        fetched_at_ms: None,
                        seq: 0,
                        query_tag: query_tag.map(str::to_string),
                    },
                );
            return true;
        }
        let windows = windows_from_rows(&rows, observed_at_ms, provider);
        self.seq_counter = self.seq_counter.wrapping_add(1).max(1);
        let seq = self.seq_counter;
        self.snapshots
            .entry(entry_key.to_string())
            .or_default()
            .insert(
                key_id.to_string(),
                KeyUsageSnapshot {
                    rows,
                    windows,
                    balance: None,
                    status,
                    fetched_at_ms,
                    seq,
                    query_tag: query_tag.map(str::to_string),
                },
            );
        true
    }

    /// 在成功快照（`fetched_at_ms.is_some()`）上绑定本轮解析出的结构化余额证据。
    /// 不改动 `seq` / `fetched_at_ms` / 冷却因果字段；仅在调用方已确认轮次与凭据代次可写后调用。
    pub fn set_snapshot_balance(
        &mut self,
        entry_key: &str,
        key_id: &str,
        balance: Option<BalanceInfo>,
    ) {
        if let Some(snap) = self
            .snapshots
            .get_mut(entry_key)
            .and_then(|m| m.get_mut(key_id))
        {
            if snap.fetched_at_ms.is_some() {
                snap.balance = balance;
            }
        }
    }

    /// 分配该入口下一次轮询的递增轮次号（仅短暂持锁，网络查询在锁外进行）。
    pub fn begin_poll_round(&mut self, entry_key: &str) -> u64 {
        let st = self.poll_rounds.entry(entry_key.to_string()).or_default();
        st.next_round = st.next_round.wrapping_add(1).max(1);
        st.next_round
    }

    /// 在调用方持有的同一 `&mut self`（池锁）内原子完成整轮提交条件检查与写入：
    /// 仅当 `round_id` 大于该入口已完成的最大轮次时执行 `write_fn` 并记录完成轮次返回 `true`；
    /// 已被更新完成轮次取代的旧轮次直接返回 `false`，不执行 `write_fn`（不写任何槽位）。
    pub fn commit_poll_round<F>(&mut self, entry_key: &str, round_id: u64, write_fn: F) -> bool
    where
        F: FnOnce(&mut Self),
    {
        let completed = self
            .poll_rounds
            .get(entry_key)
            .map(|s| s.completed_round)
            .unwrap_or(0);
        if round_id <= completed {
            return false;
        }
        self.poll_rounds
            .entry(entry_key.to_string())
            .or_default()
            .completed_round = round_id;
        write_fn(self);
        true
    }

    pub fn snapshot(&self, entry_key: &str, key_id: &str) -> Option<&KeyUsageSnapshot> {
        self.snapshots.get(entry_key)?.get(key_id)
    }

    pub fn route_snapshots(&self, entry_key: &str) -> HashMap<String, KeyUsageSnapshot> {
        self.snapshots.get(entry_key).cloned().unwrap_or_default()
    }

    fn snap_seq(&self, entry_key: &str, key_id: &str) -> Option<u64> {
        self.snapshot(entry_key, key_id).map(|s| s.seq)
    }

    fn cooldown_active(
        &self,
        entry_key: &str,
        key_id: &str,
        kind: WindowKind,
        now_ms: i64,
    ) -> bool {
        let Some(cd) = self
            .cooldowns
            .get(&(entry_key.to_string(), key_id.to_string(), kind))
        else {
            return false;
        };
        match cd.until_ms {
            Some(until) => until > now_ms,
            None => self.snapshot(entry_key, key_id).is_none_or(|s| {
                s.seq <= cd.snapshot_seq_at_set || s.fetched_at_ms.is_none_or(|f| f <= cd.set_at_ms)
            }),
        }
    }

    /// 配额错误冷却：有未来 reset 冷却到 reset；无 reset 冷却到下一次快照更新（seq 前进），不猜周期。
    pub fn record_quota_cooldown(
        &mut self,
        entry_key: &str,
        key_id: &str,
        kind: WindowKind,
        now_ms: i64,
    ) {
        let reset_until = self
            .snapshot(entry_key, key_id)
            .and_then(|s| s.windows.iter().find(|w| w.kind == kind))
            .and_then(|w| w.reset_at_ms)
            .filter(|r| *r > now_ms);
        self.insert_cooldown(entry_key, key_id, kind, reset_until, now_ms);
    }

    /// 余额制（DeepSeek）明确余额不足冷却：不猜重置周期，冷却到下一次 seq 前进且
    /// `fetched_at_ms` 严格晚于冷却写入时间的成功快照。内部用 `Month` 键存放无 reset 冷却项
    /// （DeepSeek 快照无 Plan 窗口，`key_has_active_cooldown` 统一检查各窗口冷却键）。
    pub fn record_balance_cooldown(&mut self, entry_key: &str, key_id: &str, now_ms: i64) {
        self.insert_cooldown(entry_key, key_id, WindowKind::Month, None, now_ms);
    }

    fn insert_cooldown(
        &mut self,
        entry_key: &str,
        key_id: &str,
        kind: WindowKind,
        until_ms: Option<i64>,
        now_ms: i64,
    ) {
        let seq_now = self.snap_seq(entry_key, key_id).unwrap_or(0);
        self.cooldowns.insert(
            (entry_key.to_string(), key_id.to_string(), kind),
            WindowCooldown {
                until_ms,
                snapshot_seq_at_set: seq_now,
                set_at_ms: now_ms,
            },
        );
        while self.cooldowns.len() > MAX_COOLDOWN_ENTRIES {
            let oldest = self
                .cooldowns
                .iter()
                .min_by_key(|(_, c)| c.set_at_ms)
                .map(|(k, _)| k.clone());
            let Some(k) = oldest else { break };
            self.cooldowns.remove(&k);
        }
    }

    pub fn key_has_active_cooldown(&self, entry_key: &str, key_id: &str, now_ms: i64) -> bool {
        [
            WindowKind::FiveHour,
            WindowKind::Week,
            WindowKind::Month,
            WindowKind::MonthCode,
        ]
        .iter()
        .any(|k| self.cooldown_active(entry_key, key_id, *k, now_ms))
    }

    pub fn active_cooldown_until(&self, entry_key: &str, key_id: &str, now_ms: i64) -> Option<i64> {
        [
            WindowKind::FiveHour,
            WindowKind::Week,
            WindowKind::Month,
            WindowKind::MonthCode,
        ]
        .into_iter()
        .filter(|k| self.cooldown_active(entry_key, key_id, *k, now_ms))
        .filter_map(|k| {
            self.cooldowns
                .get(&(entry_key.to_string(), key_id.to_string(), k))
                .and_then(|c| c.until_ms)
        })
        .max()
    }

    pub fn clear_mappings_for_entry(&mut self, entry_key: &str) {
        let prefix = format!("{entry_key}\u{1f}");
        self.mappings.retain(|k, _| !k.starts_with(&prefix));
    }
}

pub struct SelectParams<'a> {
    pub entry_key: &'a str,
    pub real_model: &'a str,
    pub provider: Provider,
    pub keys_meta: &'a [EntryKeyMeta],
    pub configured_key_ids: &'a HashSet<String>,
    pub body: &'a Value,
    pub now_ms: i64,
    /// 入口是否配置了用量查询（`balance::resolve_query(route).is_some()`）。
    pub quota_expected: bool,
}

/// 只从真实稳定字段提取 stableId，绝不读取 previous_response_id 或哈希正文。
pub fn stable_id_from_body(body: &Value) -> Option<String> {
    if let Some(s) = body
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(format!("pk:{s}"));
    }
    if let Some(s) = body
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(format!("conv:{s}"));
    }
    None
}

fn scope_key_for(body: &Value, real_model: &str) -> String {
    match stable_id_from_body(body) {
        Some(sid) => format!("sid:{sid}"),
        None => format!("model:{}", real_model.trim()),
    }
}

#[derive(Clone, Copy, Default)]
struct WEval {
    known: bool,
    exhausted_now: bool,
    reset_for_sort: Option<i64>,
    remaining_ratio: Option<f64>,
}

struct CandEval {
    meta: EntryKeyMeta,
    month: WEval,
    week: WEval,
    five_h: WEval,
    balance: Option<BalanceInfo>,
}

/// 降序浮点包装（`f64::total_cmp` 保证全序；候选余额均已在入口过滤为非 NaN 的有限数）。
#[derive(Clone, Copy, Debug)]
struct DescAmount(f64);

impl PartialEq for DescAmount {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0).is_eq()
    }
}

impl Eq for DescAmount {}

impl PartialOrd for DescAmount {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DescAmount {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.0.total_cmp(&self.0)
    }
}

impl CandEval {
    fn sort_key(&self, has_week: bool, priority: i64) -> [i64; 7] {
        let any_known = self.month.known || self.five_h.known || (has_week && self.week.known);
        let unknown_group = if any_known { 0 } else { 1 };
        let reset_key = |w: &WEval| w.reset_for_sort.unwrap_or(i64::MAX);
        let ratio_key = |w: &WEval| {
            w.remaining_ratio
                .filter(|_| w.known)
                .map(|r| -((r * 1_000_000.0).round() as i64))
                .unwrap_or(i64::MAX)
        };
        [
            unknown_group,
            reset_key(&self.month),
            if has_week { reset_key(&self.week) } else { 0 },
            reset_key(&self.five_h),
            ratio_key(&self.month),
            ratio_key(&self.five_h),
            priority,
        ]
    }

    /// 余额模式排序键：已知可用余额组优先于未知余额组；基准币种组内按余额降序；
    /// 非基准币种不参与金额比较，回退配置 `priority`（外层再按 `keyId` 稳定决胜）。
    fn balance_rank_key(
        &self,
        preferred_currency: Option<&str>,
    ) -> (u8, u8, Option<DescAmount>, i64) {
        match &self.balance {
            Some(b) => {
                let same_currency =
                    preferred_currency.is_none_or(|cur| b.currency.eq_ignore_ascii_case(cur));
                let tier = if same_currency { 0 } else { 1 };
                let amount_key = if tier == 0 {
                    Some(DescAmount(b.amount))
                } else {
                    None
                };
                (0, tier, amount_key, self.meta.priority)
            }
            None => (1, 0, None, self.meta.priority),
        }
    }
}

fn weval_of(windows: &[QuotaWindowState], kind: WindowKind) -> WEval {
    match windows.iter().find(|w| w.kind == kind) {
        Some(w) => {
            let known = w.remaining_ratio.is_some();
            WEval {
                known,
                exhausted_now: w.exhausted,
                reset_for_sort: if known { w.reset_at_ms } else { None },
                remaining_ratio: if known { w.remaining_ratio } else { None },
            }
        }
        None => WEval::default(),
    }
}

impl KeyPoolState {
    fn eval_candidates(&self, params: &SelectParams, exclude: &HashSet<String>) -> Vec<CandEval> {
        let has_week = params.provider != Provider::Kimi;
        let is_balance_mode = params.provider == Provider::DeepSeek;
        let mut out = Vec::new();
        for km in params.keys_meta {
            if !km.enabled
                || !params.configured_key_ids.contains(&km.id)
                || exclude.contains(&km.id)
            {
                continue;
            }
            if self.key_has_active_cooldown(params.entry_key, &km.id, params.now_ms) {
                continue;
            }
            let snapshot = self.snapshot(params.entry_key, &km.id);
            if is_balance_mode {
                // 余额模式：只用结构化余额证据，不读 Plan 窗口；available=false 或余额 <=0 排除，
                // 余额未知（None）不排除也不当作 0。
                let balance = snapshot.and_then(|s| s.balance.clone());
                if let Some(b) = &balance {
                    if b.available == Some(false) || b.amount <= 0.0 {
                        continue;
                    }
                }
                out.push(CandEval {
                    meta: km.clone(),
                    month: WEval::default(),
                    week: WEval::default(),
                    five_h: WEval::default(),
                    balance,
                });
                continue;
            }
            let eff_windows: Vec<QuotaWindowState> = match snapshot {
                Some(snap) => effective_windows(snap, params.now_ms),
                None => Vec::new(),
            };
            let month_kind = if params.provider == Provider::Kimi {
                if eff_windows.iter().any(|w| w.kind == WindowKind::MonthCode) {
                    WindowKind::MonthCode
                } else {
                    WindowKind::Month
                }
            } else if eff_windows.iter().any(|w| w.kind == WindowKind::Month) {
                WindowKind::Month
            } else {
                WindowKind::MonthCode
            };
            let month = weval_of(&eff_windows, month_kind);
            let five_h = weval_of(&eff_windows, WindowKind::FiveHour);
            let week = if has_week {
                weval_of(&eff_windows, WindowKind::Week)
            } else {
                WEval::default()
            };
            // 明确耗尽且 reset 未到的窗口直接排除（Kimi month-code 耗尽排除优先于 month 余额）。
            let any_exhausted =
                month.exhausted_now || five_h.exhausted_now || (has_week && week.exhausted_now);
            if any_exhausted {
                continue;
            }
            out.push(CandEval {
                meta: km.clone(),
                month,
                week,
                five_h,
                balance: None,
            });
        }
        out
    }

    /// 余额排序基准币种：当前映射 Key 的币种在合格候选中仍有可用项则优先沿用；
    /// 否则（无当前币种或当前币种已无合格候选）回退到候选中 `priority` 最小（再按 `keyId`）
    /// 且已知余额 Key 的币种；不做汇率换算。全部候选余额未知时返回 `None`。
    fn balance_preferred_currency(
        &self,
        params: &SelectParams,
        cands: &[CandEval],
    ) -> Option<String> {
        let has_cands_currency = |cur: &str| {
            cands.iter().any(|c| {
                c.balance
                    .as_ref()
                    .is_some_and(|b| b.currency.eq_ignore_ascii_case(cur))
            })
        };
        let map_key = format!(
            "{}\u{1f}{}",
            params.entry_key,
            scope_key_for(params.body, params.real_model)
        );
        if let Some(cur) = self
            .mappings
            .get(&map_key)
            .and_then(|m| self.snapshot(params.entry_key, &m.key_id))
            .and_then(|s| s.balance.as_ref())
            .map(|b| b.currency.as_str())
            .filter(|cur| has_cands_currency(cur))
        {
            return Some(cur.to_string());
        }
        let mut known: Vec<&CandEval> = cands.iter().filter(|c| c.balance.is_some()).collect();
        known.sort_by(|a, b| {
            a.meta
                .priority
                .cmp(&b.meta.priority)
                .then_with(|| a.meta.id.cmp(&b.meta.id))
        });
        known
            .first()
            .and_then(|c| c.balance.as_ref())
            .map(|b| b.currency.clone())
    }

    fn ranked_ids(&self, params: &SelectParams, exclude: &HashSet<String>) -> Vec<String> {
        let has_week = params.provider != Provider::Kimi;
        let mut cands = self.eval_candidates(params, exclude);
        if params.provider == Provider::DeepSeek {
            let preferred_currency = self.balance_preferred_currency(params, &cands);
            cands.sort_by(|a, b| {
                a.balance_rank_key(preferred_currency.as_deref())
                    .cmp(&b.balance_rank_key(preferred_currency.as_deref()))
                    .then_with(|| a.meta.id.cmp(&b.meta.id))
            });
        } else {
            cands.sort_by(|a, b| {
                a.sort_key(has_week, a.meta.priority)
                    .cmp(&b.sort_key(has_week, b.meta.priority))
                    .then_with(|| a.meta.id.cmp(&b.meta.id))
            });
        }
        cands.into_iter().map(|c| c.meta.id).collect()
    }

    /// 仅在新会话、空闲超时重选、映射 Key 离开合格候选集（已知耗尽/冷却/停用/未配置）、临时映射首次有效额度确认或显式重选时计算；健康映射在集合内保持粘性。
    pub fn select_key(&mut self, params: &SelectParams) -> Option<String> {
        let scope = scope_key_for(params.body, params.real_model);
        let map_key = format!("{}\u{1f}{}", params.entry_key, scope);
        let has_week = params.provider != Provider::Kimi;
        let is_balance_mode = params.provider == Provider::DeepSeek;
        // 有效证据沿用 CandEval 有效窗口（pct 已知且 reset 未到），不看 seq/fetched_at_ms；
        // cands 已排除停用/未配置/冷却中/明确耗尽窗口的 Key。
        let cands = self.eval_candidates(params, &HashSet::new());
        let any_valid_evidence = if is_balance_mode {
            cands.iter().any(|c| c.balance.is_some())
        } else {
            cands
                .iter()
                .any(|c| c.month.known || c.five_h.known || (has_week && c.week.known))
        };

        if let Some(existing) = self.mappings.get(&map_key).cloned() {
            let idle = params.now_ms.saturating_sub(existing.last_used_at) >= IDLE_RESELECT_MS;
            // 普通映射与临时映射统一资格口径：必须仍在当前合格候选 `cands` 中才可用
            // （`cands` 已排除停用/未配置/冷却中及未复位月/周/5h 已知耗尽窗口）。
            // 健康映射在集合内保持粘性（普通映射不因他 Key 排名更优切换）；离开集合才走下方 ranked_ids。
            let mapped_usable = cands.iter().any(|c| c.meta.id == existing.key_id);
            // 仅 provisional 映射在入口有查询预期且已有候选出现有效额度证据时重选一次并转正常；
            // 未返回/失败/空结果/pct 未知/已过期窗口均无有效证据，保持 provisional 与原选择。
            let provisional_reselect =
                existing.provisional && params.quota_expected && any_valid_evidence;
            if !idle && mapped_usable && !provisional_reselect {
                if let Some(m) = self.mappings.get_mut(&map_key) {
                    m.last_used_at = params.now_ms;
                }
                return Some(existing.key_id);
            }
        }
        let best = self
            .ranked_ids(params, &HashSet::new())
            .into_iter()
            .next()?;
        // 仅当入口确实配置用量查询且当前所有候选均缺乏有效额度证据时标为 provisional。
        let provisional = params.quota_expected && !any_valid_evidence;
        self.mappings.insert(
            map_key,
            StickyMapping {
                key_id: best.clone(),
                last_used_at: params.now_ms,
                provisional,
            },
        );
        self.prune_mappings();
        Some(best)
    }

    /// 配额错误重选备用 Key：按资格与排序计算但不预先改粘性映射（备用成功后才提交映射）。
    pub fn select_backup(
        &self,
        params: &SelectParams,
        exclude: &HashSet<String>,
    ) -> Option<String> {
        self.ranked_ids(params, exclude).into_iter().next()
    }

    /// 备用成功后提交新的粘性映射。
    pub fn commit_mapping(
        &mut self,
        entry_key: &str,
        real_model: &str,
        body: &Value,
        key_id: &str,
        now_ms: i64,
    ) {
        let scope = scope_key_for(body, real_model);
        let map_key = format!("{entry_key}\u{1f}{scope}");
        self.mappings.insert(
            map_key,
            StickyMapping {
                key_id: key_id.to_string(),
                last_used_at: now_ms,
                provisional: false,
            },
        );
        self.prune_mappings();
    }

    /// 测试/诊断用只读接口：查看某作用域当前映射的 keyId。
    pub fn current_mapping(
        &self,
        entry_key: &str,
        body: &Value,
        real_model: &str,
    ) -> Option<String> {
        let map_key = format!("{entry_key}\u{1f}{}", scope_key_for(body, real_model));
        self.mappings.get(&map_key).map(|m| m.key_id.clone())
    }

    /// 诊断/测试只读接口：该作用域当前粘性映射是否仍为待首轮有效额度确认的临时映射。
    pub fn mapping_is_provisional(&self, entry_key: &str, body: &Value, real_model: &str) -> bool {
        let map_key = format!("{entry_key}\u{1f}{}", scope_key_for(body, real_model));
        self.mappings.get(&map_key).is_some_and(|m| m.provisional)
    }

    pub fn mapping_count(&self) -> usize {
        self.mappings.len()
    }

    fn prune_mappings(&mut self) {
        while self.mappings.len() > MAX_STICKY_MAPPINGS {
            let oldest = self
                .mappings
                .iter()
                .min_by(|(ka, a), (kb, b)| {
                    a.last_used_at.cmp(&b.last_used_at).then_with(|| ka.cmp(kb))
                })
                .map(|(k, _)| k.clone());
            let Some(k) = oldest else { break };
            self.mappings.remove(&k);
        }
    }
}

/// 供 `get_balances` 输出的有效窗口状态数组（已过 reset 的旧耗尽转为未耗尽且 remainingRatio=null）。
pub fn effective_windows_json(snap: &KeyUsageSnapshot, now_ms: i64) -> Vec<Value> {
    effective_windows(snap, now_ms)
        .into_iter()
        .map(|w| {
            json!({
                "kind": w.kind,
                "remainingRatio": w.remaining_ratio,
                "resetAtMs": w.reset_at_ms,
                "exhausted": w.exhausted,
                "fetchedAtMs": w.fetched_at_ms,
            })
        })
        .collect()
}

/// 明确配额耗尽错误判定（仅 429 且带配额语义；非配额限流 429 / 401 / 403 / 413 / 5xx 一律 false）。
pub fn is_quota_exhausted_error(status: u16, body: &[u8]) -> bool {
    if status != 429 {
        return false;
    }
    let lower_text = String::from_utf8_lossy(body).to_ascii_lowercase();
    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        let e = v.get("error").unwrap_or(&v);
        let t = e
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let c = e
            .get("code")
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(
            t.as_str(),
            "insufficient_quota" | "billing_hard_limit_reached" | "usage_limit_reached"
        ) || matches!(
            c.as_str(),
            "insufficient_quota"
                | "quota_exceeded"
                | "usage_limit_reached"
                | "billing_hard_limit_reached"
                | "quota_exhausted"
        ) {
            return true;
        }
    }
    [
        "insufficient_quota",
        "exceeded your current quota",
        "quota exceeded",
        "quota exhausted",
        "usage limit reached",
        "额度已用尽",
        "额度不足",
        "额度耗尽",
        "额度已用完",
        "套餐额度已用完",
    ]
    .iter()
    .any(|pat| lower_text.contains(pat))
}

/// 明确余额不足错误判定（仅用于 DeepSeek 余额制路由）：
/// HTTP 402（DeepSeek 官方余额不足状态码）或响应明确含 `insufficient balance` / `余额不足` 等字样。
/// 非 DeepSeek 路由、普通 400/401/403、RPM 限流 429、5xx 一律 `false`。
pub fn is_balance_insufficient_error(provider: Provider, status: u16, body: &[u8]) -> bool {
    if provider != Provider::DeepSeek {
        return false;
    }
    if status == 402 {
        return true;
    }
    // 文本特征只在 400 / 429 上采纳，401/403 认证权限与 413/5xx 等绝不因文本巧合误切换。
    if !matches!(status, 400 | 429) {
        return false;
    }
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        "insufficient balance",
        "insufficient_balance",
        "balance_insufficient",
        "余额不足",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
}

/// 配额错误对应的窗口：优先看错误文案明确指出的窗口，否则用当前最低剩余窗口，最后回退主窗口。
pub fn infer_quota_window_kind(
    body: &[u8],
    provider: Provider,
    snapshot: Option<&KeyUsageSnapshot>,
    now_ms: i64,
) -> WindowKind {
    let msg = String::from_utf8_lossy(body).to_ascii_lowercase();
    if msg.contains("5h")
        || msg.contains("5-hour")
        || msg.contains("5 hour")
        || msg.contains("5 小时")
    {
        return WindowKind::FiveHour;
    }
    if msg.contains("month-code") || msg.contains("月编程") {
        return WindowKind::MonthCode;
    }
    if (msg.contains("week") || msg.contains("weekly") || msg.contains("周"))
        && provider != Provider::Kimi
    {
        return WindowKind::Week;
    }
    if msg.contains("month") || msg.contains("monthly") || msg.contains("月") {
        if provider == Provider::Kimi {
            return WindowKind::MonthCode;
        }
        return WindowKind::Month;
    }
    if let Some(snap) = snapshot {
        let eff = effective_windows(snap, now_ms);
        if let Some(best) = eff
            .iter()
            .filter(|w| w.remaining_ratio.is_some() || w.exhausted)
            .min_by(|a, b| {
                a.remaining_ratio
                    .unwrap_or(0.0)
                    .partial_cmp(&b.remaining_ratio.unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        {
            return best.kind;
        }
    }
    match provider {
        Provider::Kimi => WindowKind::MonthCode,
        _ => WindowKind::Month,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const T0: i64 = 1_800_000_000_000;

    fn row(label: &str, win: Option<u64>, pct: Option<i64>, reset_at: Option<i64>) -> QuotaRow {
        QuotaRow {
            label: label.to_string(),
            pct,
            // 故意放入不可解析的格式化文本：若反推文本会出错，测试即失败。
            reset: reset_at.map(|_| "NOT-A-DATE-TEXT".to_string()),
            reset_at_ms: reset_at,
            window_secs: win,
            detail: None,
        }
    }

    fn m_code(pct: Option<i64>, reset: Option<i64>) -> QuotaRow {
        row("月编程额度", Some(2_592_000), pct, reset)
    }
    fn m_total(pct: Option<i64>, reset: Option<i64>) -> QuotaRow {
        row("月总额度", Some(2_592_000), pct, reset)
    }
    fn h5(pct: Option<i64>, reset: Option<i64>) -> QuotaRow {
        row("5h 额度", Some(18_000), pct, reset)
    }
    fn wk(pct: Option<i64>, reset: Option<i64>) -> QuotaRow {
        row("周额度", Some(604_800), pct, reset)
    }

    fn km(id: &str, priority: i64, enabled: bool) -> EntryKeyMeta {
        EntryKeyMeta {
            id: id.to_string(),
            label: id.to_string(),
            enabled,
            priority,
        }
    }

    fn put(pool: &mut KeyPoolState, kid: &str, rows: Vec<QuotaRow>, provider: Provider, now: i64) {
        pool.put_snapshot("e", kid, rows, "ok".to_string(), Some(now), provider, now);
    }

    fn sp<'a>(
        provider: Provider,
        keys: &'a [EntryKeyMeta],
        configured: &'a HashSet<String>,
        body: &'a Value,
        now: i64,
    ) -> SelectParams<'a> {
        SelectParams {
            entry_key: "e",
            real_model: "m",
            provider,
            keys_meta: keys,
            configured_key_ids: configured,
            body,
            now_ms: now,
            quota_expected: false,
        }
    }

    fn cfg_all(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn failed_put_snapshot_preserves_known_windows_seq_and_cooldown() {
        let now = 10_000_000i64;
        let mut pool = KeyPoolState::new();
        put(
            &mut pool,
            "k1",
            vec![m_code(Some(100), None)],
            Provider::Kimi,
            now,
        );
        let s0 = pool.snapshot("e", "k1").unwrap().clone();
        assert!(s0.windows.iter().any(|w| w.exhausted));
        pool.record_quota_cooldown("e", "k1", WindowKind::MonthCode, now);
        assert!(pool.cooldown_active("e", "k1", WindowKind::MonthCode, now));

        // 失败轮询（fetched_at_ms=None）：保留已知窗口与 seq，但状态必须反映失败。
        pool.put_snapshot(
            "e",
            "k1",
            Vec::new(),
            "查询失败：mock timeout".to_string(),
            None,
            Provider::Kimi,
            now + 5_000,
        );
        {
            let s = pool.snapshot("e", "k1").unwrap();
            assert_eq!(
                s.rows.iter().map(|r| r.pct).collect::<Vec<_>>(),
                vec![Some(100)]
            );
            assert_eq!(s.windows, s0.windows);
            assert_eq!(s.fetched_at_ms, s0.fetched_at_ms);
            assert_eq!(s.seq, s0.seq, "失败快照不得推进冷却代次 seq");
            assert_eq!(s.status, "查询失败：mock timeout");
            assert!(
                pool.cooldown_active("e", "k1", WindowKind::MonthCode, now),
                "失败轮询不得解除无 reset 时间的配额冷却"
            );
        }

        // 成功但空结果（fetched_at_ms=Some）：是真正的新空快照，推进 seq 并解除等待快照冷却。
        pool.put_snapshot(
            "e",
            "k1",
            Vec::new(),
            "ok".to_string(),
            Some(now + 10_000),
            Provider::Kimi,
            now + 10_000,
        );
        {
            let s = pool.snapshot("e", "k1").unwrap();
            assert!(s.rows.is_empty() && s.windows.is_empty());
            assert_eq!(s.fetched_at_ms, Some(now + 10_000));
            assert!(s.seq > s0.seq);
            assert_eq!(s.status, "ok");
            assert!(!pool.cooldown_active("e", "k1", WindowKind::MonthCode, now));
        }

        // 边界：尚未有任何快照就先记录了冷却，失败快照也不能把它冲掉。
        pool.record_quota_cooldown("e", "k-fresh", WindowKind::FiveHour, now);
        pool.put_snapshot(
            "e",
            "k-fresh",
            Vec::new(),
            "查询失败：offline".to_string(),
            None,
            Provider::Kimi,
            now + 1_000,
        );
        assert!(pool.cooldown_active("e", "k-fresh", WindowKind::FiveHour, now));
        assert_eq!(
            pool.snapshot("e", "k-fresh").unwrap().status,
            "查询失败：offline"
        );
    }
    #[test]
    fn structured_windows_ignore_reset_text_and_reset_passed_unknown() {
        let r = windows_from_rows(&[h5(Some(100), Some(T0 + 100_000))], T0, Provider::Glm);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].kind, WindowKind::FiveHour);
        assert_eq!(r[0].reset_at_ms, Some(T0 + 100_000));
        assert!(r[0].exhausted);
        assert_eq!(r[0].remaining_ratio, Some(0.0));

        // 缺失 pct -> unknown（remainingRatio None、exhausted false），不当 0。
        let unk = windows_from_rows(&[h5(None, Some(T0 + 100_000))], T0, Provider::Glm);
        assert_eq!(unk[0].remaining_ratio, None);
        assert!(!unk[0].exhausted);

        // Kimi 过滤 week，GLM 保留 week。
        let kr = windows_from_rows(
            &[wk(Some(30), None), m_code(Some(20), None)],
            T0,
            Provider::Kimi,
        );
        assert!(kr.iter().all(|w| w.kind != WindowKind::Week));
        let gr = windows_from_rows(&[wk(Some(30), None)], T0, Provider::Glm);
        assert_eq!(gr[0].kind, WindowKind::Week);

        // resetAtMs 已过：解除 exhaustion 且视为 unknown（remainingRatio None）。
        let mut pool = KeyPoolState::new();
        put(
            &mut pool,
            "old",
            vec![h5(Some(100), Some(T0 - 1000))],
            Provider::Glm,
            T0 - 10_000,
        );
        let snap = pool.snapshot("e", "old").unwrap();
        let eff = effective_windows(snap, T0);
        assert!(!eff[0].exhausted);
        assert_eq!(eff[0].remaining_ratio, None);
        let j = effective_windows_json(snap, T0);
        assert_eq!(j[0]["kind"], "5h");
        assert_eq!(j[0]["exhausted"], false);
        assert!(j[0]["remainingRatio"].is_null());
    }

    #[test]
    fn ranking_order_month_week_5h_ratio_priority_and_kimi_monthcode() {
        let body = json!({"prompt_cache_key": "x"});
        let keys = [km("kA", 1, true), km("kB", 1, true)];
        let cfg = cfg_all(&["kA", "kB"]);

        // GLM：月 reset 近者优先。
        let mut p = KeyPoolState::new();
        put(
            &mut p,
            "kA",
            vec![
                m_total(Some(50), Some(T0 + 900_000)),
                wk(Some(10), Some(T0 + 10_000)),
                h5(Some(10), Some(T0 + 10_000)),
            ],
            Provider::Glm,
            T0,
        );
        put(
            &mut p,
            "kB",
            vec![
                m_total(Some(50), Some(T0 + 500_000)),
                wk(Some(90), Some(T0 + 900_000)),
                h5(Some(90), Some(T0 + 900_000)),
            ],
            Provider::Glm,
            T0,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body, T0))
                .as_deref(),
            Some("kB")
        );

        // 月 reset 相同 -> week reset 近者优先。
        let mut p = KeyPoolState::new();
        put(
            &mut p,
            "kA",
            vec![
                m_total(Some(50), Some(T0 + 500_000)),
                wk(Some(50), Some(T0 + 900_000)),
            ],
            Provider::Glm,
            T0,
        );
        put(
            &mut p,
            "kB",
            vec![
                m_total(Some(50), Some(T0 + 500_000)),
                wk(Some(50), Some(T0 + 200_000)),
            ],
            Provider::Glm,
            T0,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body, T0))
                .as_deref(),
            Some("kB")
        );

        // 月、周 reset 相同 -> 5h reset 近者优先。
        let mut p = KeyPoolState::new();
        put(
            &mut p,
            "kA",
            vec![
                m_total(Some(50), Some(T0 + 500_000)),
                wk(Some(50), Some(T0 + 200_000)),
                h5(Some(50), Some(T0 + 800_000)),
            ],
            Provider::Glm,
            T0,
        );
        put(
            &mut p,
            "kB",
            vec![
                m_total(Some(50), Some(T0 + 500_000)),
                wk(Some(50), Some(T0 + 200_000)),
                h5(Some(50), Some(T0 + 100_000)),
            ],
            Provider::Glm,
            T0,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body, T0))
                .as_deref(),
            Some("kB")
        );

        // reset 都相同 -> 剩余比例高者优先。
        let mut p = KeyPoolState::new();
        put(
            &mut p,
            "kA",
            vec![m_total(Some(60), Some(T0 + 500_000))],
            Provider::Glm,
            T0,
        );
        put(
            &mut p,
            "kB",
            vec![m_total(Some(10), Some(T0 + 500_000))],
            Provider::Glm,
            T0,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body, T0))
                .as_deref(),
            Some("kB")
        );

        // 全相同 -> priority 升序、再 keyId 字典序。
        let keys_p = [
            km("z-id", 2, true),
            km("b-id", 1, true),
            km("a-id", 1, true),
        ];
        let cfg_p = cfg_all(&["z-id", "b-id", "a-id"]);
        let mut p = KeyPoolState::new();
        for kid in ["z-id", "b-id", "a-id"] {
            put(
                &mut p,
                kid,
                vec![m_total(Some(10), Some(T0 + 500_000))],
                Provider::Glm,
                T0,
            );
        }
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys_p, &cfg_p, &body, T0))
                .as_deref(),
            Some("a-id")
        );

        // Kimi：month-code=0 即使 month 有余也排除；month-code 缺失才回退 month。
        let kkeys = [km("k1", 0, true), km("k2", 5, true)];
        let kcfg = cfg_all(&["k1", "k2"]);
        let mut kp = KeyPoolState::new();
        put(
            &mut kp,
            "k1",
            vec![
                m_total(Some(10), Some(T0 + 500_000)),
                m_code(Some(100), Some(T0 + 500_000)),
            ],
            Provider::Kimi,
            T0,
        );
        put(
            &mut kp,
            "k2",
            vec![
                m_total(Some(80), Some(T0 + 500_000)),
                m_code(Some(50), Some(T0 + 500_000)),
            ],
            Provider::Kimi,
            T0,
        );
        assert_eq!(
            kp.select_key(&sp(Provider::Kimi, &kkeys, &kcfg, &body, T0))
                .as_deref(),
            Some("k2")
        );

        // 全部 month-code 耗尽 -> 无候选（返回 None，不放行耗尽 Key）。
        put(
            &mut kp,
            "k2",
            vec![m_code(Some(100), Some(T0 + 500_000))],
            Provider::Kimi,
            T0,
        );
        let body_new_scope = json!({"prompt_cache_key": "fresh-scope"});
        assert!(kp
            .select_key(&sp(Provider::Kimi, &kkeys, &kcfg, &body_new_scope, T0))
            .is_none());

        // month-code 缺失 -> 回退 month。
        let mut kp2 = KeyPoolState::new();
        put(
            &mut kp2,
            "k1",
            vec![m_total(Some(40), Some(T0 + 500_000))],
            Provider::Kimi,
            T0,
        );
        put(
            &mut kp2,
            "k2",
            vec![m_total(Some(100), Some(T0 + 500_000))],
            Provider::Kimi,
            T0,
        );
        assert_eq!(
            kp2.select_key(&sp(Provider::Kimi, &kkeys, &kcfg, &body, T0))
                .as_deref(),
            Some("k1")
        );

        // 未知排在已知可用后（不视为充足）；全未知按 priority/keyId；停用/未配置排除。
        let ukeys = [
            km("unknown", 0, true),
            km("known", 9, true),
            km("disabled", -10, false),
            km("unconfig", -20, true),
        ];
        let ucfg = cfg_all(&["unknown", "known", "disabled"]); // unconfig 不在 configured 集
        let mut up = KeyPoolState::new();
        put(
            &mut up,
            "known",
            vec![m_total(Some(99), Some(T0 + 500_000))],
            Provider::Kimi,
            T0,
        );
        put(
            &mut up,
            "disabled",
            vec![m_total(Some(0), Some(T0 + 500_000))],
            Provider::Kimi,
            T0,
        );
        put(
            &mut up,
            "unconfig",
            vec![m_total(Some(0), Some(T0 + 500_000))],
            Provider::Kimi,
            T0,
        );
        assert_eq!(
            up.select_key(&sp(Provider::Kimi, &ukeys, &ucfg, &body, T0))
                .as_deref(),
            Some("known")
        );

        let all_unk_keys = [km("u-b", 0, true), km("u-a", 0, true)];
        let uu_cfg = cfg_all(&["u-b", "u-a"]);
        let mut up2 = KeyPoolState::new();
        assert_eq!(
            up2.select_key(&sp(Provider::Kimi, &all_unk_keys, &uu_cfg, &body, T0))
                .as_deref(),
            Some("u-a")
        );
    }

    #[test]
    fn cooldowns_window_reset_and_next_snapshot_semantics() {
        let body = json!({"prompt_cache_key": "cool"});
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let mut p = KeyPoolState::new();
        put(
            &mut p,
            "k1",
            vec![
                h5(Some(50), Some(T0 + 60_000)),
                m_code(Some(10), Some(T0 + 900_000)),
            ],
            Provider::Kimi,
            T0,
        );
        put(
            &mut p,
            "k2",
            vec![h5(Some(50), Some(T0 + 60_000)), m_code(Some(10), None)],
            Provider::Kimi,
            T0,
        );

        // 5h 冷却：按窗口 reset 到期，cooldown 与 month 独立记录。
        p.record_quota_cooldown("e", "k1", WindowKind::FiveHour, T0);
        assert!(p.key_has_active_cooldown("e", "k1", T0 + 1_000));
        assert_eq!(
            p.active_cooldown_until("e", "k1", T0 + 1_000),
            Some(T0 + 60_000)
        );
        assert!(!p.cooldown_active("e", "k1", WindowKind::MonthCode, T0 + 1_000));
        assert_eq!(
            p.select_key(&sp(Provider::Kimi, &keys, &cfg, &body, T0 + 1_000))
                .as_deref(),
            Some("k2")
        );
        // reset 过后冷却解除且 k1 的 exhaustion 视为 unknown，不误判永久耗尽。
        assert!(!p.key_has_active_cooldown("e", "k1", T0 + 61_000));

        // 无 reset 冷却：时间流逝不解除，直到下一次快照更新（seq 前进）。
        p.record_quota_cooldown("e", "k2", WindowKind::MonthCode, T0);
        assert!(
            p.key_has_active_cooldown("e", "k2", T0 + 86_400_000),
            "无 reset 不得猜周期提前解除"
        );
        // 新快照到达但快照显示仍耗尽 -> 快照耗尽仍排除。
        put(
            &mut p,
            "k2",
            vec![m_code(Some(100), None)],
            Provider::Kimi,
            T0 + 90_000_000,
        );
        assert!(!p.key_has_active_cooldown("e", "k2", T0 + 90_000_001));
        assert!(
            p.select_key(&sp(Provider::Kimi, &keys, &cfg, &body, T0 + 90_000_001))
                .as_deref()
                != Some("k2")
        );
        // 下一次快照恢复非耗尽 -> 可选。
        put(
            &mut p,
            "k2",
            vec![m_code(Some(30), None)],
            Provider::Kimi,
            T0 + 95_000_000,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Kimi, &keys, &cfg, &body, T0 + 95_000_001))
                .as_deref(),
            Some("k2")
        );
    }

    #[test]
    fn sticky_active_vs_idle_30min_stable_id_and_bounded_memory() {
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let mut p = KeyPoolState::new();
        put(
            &mut p,
            "k1",
            vec![m_code(Some(10), Some(T0 + 100_000_000))],
            Provider::Kimi,
            T0,
        );
        put(
            &mut p,
            "k2",
            vec![m_code(Some(80), Some(T0 + 100_000_000))],
            Provider::Kimi,
            T0,
        );

        let b1 = json!({"prompt_cache_key": "s1", "messages": [{"role":"user","content":"alpha"}]});
        assert_eq!(
            p.select_key(&sp(Provider::Kimi, &keys, &cfg, &b1, T0))
                .as_deref(),
            Some("k1")
        );
        // 改变正文与 previous_response_id 不改变作用域映射。
        let b1_diff = json!({"prompt_cache_key": "s1", "previous_response_id": "resp-other", "messages": [{"role":"user","content":"completely different body"}]});
        assert_eq!(
            p.current_mapping("e", &b1_diff, "m"),
            p.current_mapping("e", &b1, "m")
        );
        assert_eq!(p.mapping_count(), 1);

        // 后台用量快照排名变化（非耗尽、k1 仍健康在候选集内）在活跃期不改映射。
        put(
            &mut p,
            "k1",
            vec![m_code(Some(20), Some(T0 + 100_000_000))],
            Provider::Kimi,
            T0 + 10_000,
        );
        put(
            &mut p,
            "k2",
            vec![m_code(Some(5), Some(T0 + 100_000_000))],
            Provider::Kimi,
            T0 + 10_000,
        );
        let t_active = T0 + 10 * 60_000;
        assert_eq!(
            p.select_key(&sp(Provider::Kimi, &keys, &cfg, &b1, t_active))
                .as_deref(),
            Some("k1")
        );
        // 请求活跃刷新 last_used_at：再过 20 分钟仍算活跃。
        assert_eq!(
            p.select_key(&sp(
                Provider::Kimi,
                &keys,
                &cfg,
                &b1,
                t_active + 20 * 60_000
            ))
            .as_deref(),
            Some("k1")
        );
        let last_touch = t_active + 20 * 60_000;

        // last_touch 后不足 30min 仍保持；满 30min（1_800_000ms）重选到当时最优 k2。
        // 只读检查不刷新 last_used_at。
        assert_eq!(p.current_mapping("e", &b1, "m").as_deref(), Some("k1"));
        assert_eq!(
            p.select_key(&sp(
                Provider::Kimi,
                &keys,
                &cfg,
                &b1,
                last_touch + IDLE_RESELECT_MS
            ))
            .as_deref(),
            Some("k2")
        );

        // 重算仍当前 Key 最优则不动。
        let t2 = last_touch + IDLE_RESELECT_MS;
        put(
            &mut p,
            "k2",
            vec![m_code(Some(5), Some(T0 + 100_000_000))],
            Provider::Kimi,
            t2,
        );
        put(
            &mut p,
            "k1",
            vec![m_code(Some(50), Some(T0 + 100_000_000))],
            Provider::Kimi,
            t2,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Kimi, &keys, &cfg, &b1, t2 + IDLE_RESELECT_MS))
                .as_deref(),
            Some("k2")
        );

        // stableId 各自独立：不同 stableId 在新会话各选各的最优；conversation_id 也是稳定字段。
        let b_other = json!({"conversation_id": "conv-42"});
        assert_eq!(
            stable_id_from_body(&b_other).as_deref(),
            Some("conv:conv-42")
        );
        // 当前 k2 最优 -> b_other 选 k2；把 k1 变成更优不影响 b1 活跃期映射。
        assert_eq!(
            p.select_key(&sp(
                Provider::Kimi,
                &keys,
                &cfg,
                &b_other,
                t2 + IDLE_RESELECT_MS + 10
            ))
            .as_deref(),
            Some("k2")
        );
        assert!(p.mapping_count() >= 2);

        // 无 stableId -> entry+model 入口级映射（同模型共享，跨模型独立）。
        let m_no_id_a = json!({"model": "hcy-e/m", "messages": [1]});
        let m_no_id_b = json!({"model": "hcy-e/m", "messages": ["totally new"]});
        let _ = p.select_key(&sp(Provider::Kimi, &keys, &cfg, &m_no_id_a, t2 + 100));
        let map_a = p.current_mapping("e", &m_no_id_a, "m");
        assert_eq!(map_a, p.current_mapping("e", &m_no_id_b, "m"));
        assert!(
            p.current_mapping("e", &m_no_id_a, "m2").is_none(),
            "未用过的 m2 映射不存在"
        );

        // 有界内存：超上限淘汰最久未使用映射。
        let mut bounded = KeyPoolState::new();
        for i in 0..(MAX_STICKY_MAPPINGS + 64) {
            let body = json!({"prompt_cache_key": format!("bulk-{i}")});
            bounded.select_key(&sp(Provider::Kimi, &keys, &cfg, &body, T0 + i as i64));
        }
        assert_eq!(bounded.mapping_count(), MAX_STICKY_MAPPINGS);
        assert_eq!(
            bounded.current_mapping("e", &json!({"prompt_cache_key": "bulk-0"}), "m"),
            None,
            "最老映射应被淘汰"
        );
        let newest_body = json!({"prompt_cache_key": format!("bulk-{}", MAX_STICKY_MAPPINGS + 63)});
        assert!(bounded.current_mapping("e", &newest_body, "m").is_some());
    }

    #[test]
    fn quota_error_classifier_only_explicit_quota_429() {
        let q1 = br#"{"error":{"type":"insufficient_quota","code":"insufficient_quota","message":"You exceeded your current quota"}}"#;
        assert!(is_quota_exhausted_error(429, q1));
        assert!(is_quota_exhausted_error(
            429,
            br#"{"error":{"code":"quota_exceeded","message":"Quota exceeded"}}"#
        ));
        assert!(is_quota_exhausted_error(
            429,
            r#"{"error":{"message":"月编程额度已用尽"}}"#.as_bytes()
        ));

        // 非配额 429、401/403/413/5xx 一律 false。
        assert!(!is_quota_exhausted_error(429, br#"{"error":{"type":"rate_limit_error","code":"rate_limit_exceeded","message":"Rate limit reached for requests"}}"#));
        assert!(!is_quota_exhausted_error(
            429,
            br#"{"error":{"message":"Too many requests per minute"}}"#
        ));
        for s in [401u16, 403, 413, 500, 502, 503] {
            assert!(
                !is_quota_exhausted_error(s, q1),
                "status {s} 不得判配额切换"
            );
        }
    }

    #[test]
    fn week_window_cooldown_until_reset() {
        let mut p = KeyPoolState::new();
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        put(
            &mut p,
            "k1",
            vec![wk(Some(20), Some(T0 + 100_000))],
            Provider::Glm,
            T0,
        );
        put(
            &mut p,
            "k2",
            vec![wk(Some(20), Some(T0 + 500_000))],
            Provider::Glm,
            T0,
        );
        p.record_quota_cooldown("e", "k1", WindowKind::Week, T0);
        assert_eq!(p.active_cooldown_until("e", "k1", T0), Some(T0 + 100_000));
        let body = json!({"prompt_cache_key": "wk-cool"});
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body, T0 + 10))
                .as_deref(),
            Some("k2")
        );
        // reset 时刻到达后：按周时间冷却解除（同时旧窗口数据进入未知待下轮确认）。
        assert!(!p.key_has_active_cooldown("e", "k1", T0 + 100_001));
        // 下一轮快照确认恢复且给出新的未来 reset 后，新会话重新选回 k1。
        put(
            &mut p,
            "k1",
            vec![wk(Some(10), Some(T0 + 400_000))],
            Provider::Glm,
            T0 + 100_002,
        );
        let body2 = json!({"prompt_cache_key": "wk-cool-next"});
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body2, T0 + 100_003))
                .as_deref(),
            Some("k1")
        );
    }

    #[test]
    fn explicit_empty_keys_differ_from_missing_keys() {
        let base = crate::config::UpstreamEntry {
            upstream: "https://api.kimi.com/coding/v1".to_string(),
            ..Default::default()
        };
        let mut entries = std::collections::BTreeMap::new();
        entries.insert("legacy".to_string(), base.clone());
        entries.insert(
            "cleared".to_string(),
            crate::config::UpstreamEntry {
                keys: Some(Vec::new()),
                ..base
            },
        );
        let r = crate::config::ResolvedConfig::try_from(crate::config::Config {
            entries,
            ..Default::default()
        })
        .unwrap();
        let rl = r.route_by_name("legacy").unwrap();
        let rc = r.route_by_name("cleared").unwrap();
        assert!(!rl.keys_explicit && effective_keys_for_route(rl).len() == 1);
        assert!(rc.keys_explicit && effective_keys_for_route(rc).is_empty());
    }
    fn spq<'a>(
        provider: Provider,
        keys: &'a [EntryKeyMeta],
        configured: &'a HashSet<String>,
        body: &'a Value,
        now: i64,
        quota_expected: bool,
    ) -> SelectParams<'a> {
        SelectParams {
            quota_expected,
            ..sp(provider, keys, configured, body, now)
        }
    }

    #[test]
    fn p1pr_unit_provisional_first_snapshot_reselects_then_stays_and_known_sticky() {
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let body = json!({"prompt_cache_key": "p1pr-sess-1"});

        let mut p = KeyPoolState::new();
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0, true))
                .as_deref(),
            Some("k1")
        );
        assert!(
            p.mapping_is_provisional("e", &body, "m"),
            "无证据时映射必须为 provisional"
        );
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 10_000, true))
                .as_deref(),
            Some("k1")
        );
        assert!(p.mapping_is_provisional("e", &body, "m"));

        put(
            &mut p,
            "k1",
            vec![m_code(Some(30), Some(T0 + 900_000))],
            Provider::Kimi,
            T0 + 10_500,
        );
        put(
            &mut p,
            "k2",
            vec![m_code(Some(30), Some(T0 + 300_000))],
            Provider::Kimi,
            T0 + 10_600,
        );
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 11_000, true))
                .as_deref(),
            Some("k2"),
            "有效快照到达后 provisional 应按策略改选 Key2"
        );
        assert!(
            !p.mapping_is_provisional("e", &body, "m"),
            "重选后须转正常映射"
        );
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 12_000, true))
                .as_deref(),
            Some("k2"),
            "转正常后第三次仍须保持 k2"
        );

        let mut kp = KeyPoolState::new();
        put(
            &mut kp,
            "k1",
            vec![m_code(Some(20), Some(T0 + 5_000_000))],
            Provider::Kimi,
            T0,
        );
        put(
            &mut kp,
            "k2",
            vec![m_code(Some(20), Some(T0 + 6_000_000))],
            Provider::Kimi,
            T0,
        );
        assert_eq!(
            kp.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0, true))
                .as_deref(),
            Some("k1")
        );
        assert!(
            !kp.mapping_is_provisional("e", &body, "m"),
            "有有效证据建立的映射一开始就不是 provisional"
        );
        put(
            &mut kp,
            "k2",
            vec![m_code(Some(5), Some(T0 + 2_000_000))],
            Provider::Kimi,
            T0 + 5_000,
        );
        assert_eq!(
            kp.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 10_000, true))
                .as_deref(),
            Some("k1"),
            "已有有效证据的活跃粘性不得因其他 Key 更优而切换"
        );
        assert_eq!(
            kp.select_key(&spq(
                Provider::Kimi,
                &keys,
                &cfg,
                &body,
                T0 + 10_000 + IDLE_RESELECT_MS,
                true
            ))
            .as_deref(),
            Some("k2"),
            "自最后活跃满 30 分钟空闲后重选语义不变"
        );
    }

    #[test]
    fn p1pr_unit_no_query_entry_not_provisional_and_never_reselects() {
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let body = json!({"prompt_cache_key": "p1pr-no-query"});
        let mut p = KeyPoolState::new();
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0, false))
                .as_deref(),
            Some("k1")
        );
        assert!(
            !p.mapping_is_provisional("e", &body, "m"),
            "quota_expected=false 不得标 provisional"
        );
        put(
            &mut p,
            "k1",
            vec![m_code(Some(30), Some(T0 + 900_000))],
            Provider::Kimi,
            T0 + 1_000,
        );
        put(
            &mut p,
            "k2",
            vec![m_code(Some(30), Some(T0 + 200_000))],
            Provider::Kimi,
            T0 + 1_000,
        );
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 2_000, false))
                .as_deref(),
            Some("k1"),
            "无用量查询入口映射保持原有粘性"
        );
    }

    #[test]
    fn p1pr_unit_failed_empty_unknown_pct_expired_keep_provisional_partial_success_lifts() {
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let body = json!({"prompt_cache_key": "p1pr-evidence-gates"});
        let mut p = KeyPoolState::new();
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0, true))
                .as_deref(),
            Some("k1")
        );

        p.put_snapshot(
            "e",
            "k2",
            Vec::new(),
            "查询失败: timeout".to_string(),
            None,
            Provider::Kimi,
            T0 + 100,
        );
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 200, true))
                .as_deref(),
            Some("k1")
        );
        assert!(
            p.mapping_is_provisional("e", &body, "m"),
            "失败查询后须保持 provisional"
        );

        put(&mut p, "k2", Vec::new(), Provider::Kimi, T0 + 300);
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 400, true))
                .as_deref(),
            Some("k1")
        );
        assert!(
            p.mapping_is_provisional("e", &body, "m"),
            "成功空结果不得解除 provisional"
        );

        put(
            &mut p,
            "k2",
            vec![m_code(None, Some(T0 + 300_000))],
            Provider::Kimi,
            T0 + 500,
        );
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 600, true))
                .as_deref(),
            Some("k1")
        );
        assert!(
            p.mapping_is_provisional("e", &body, "m"),
            "pct 未知不得解除 provisional"
        );

        put(
            &mut p,
            "k2",
            vec![m_code(Some(20), Some(T0 - 5_000))],
            Provider::Kimi,
            T0 + 700,
        );
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 800, true))
                .as_deref(),
            Some("k1")
        );
        assert!(
            p.mapping_is_provisional("e", &body, "m"),
            "已过期窗口不得解除 provisional"
        );

        p.put_snapshot(
            "e",
            "k1",
            Vec::new(),
            "查询失败: 401".to_string(),
            None,
            Provider::Kimi,
            T0 + 900,
        );
        put(
            &mut p,
            "k2",
            vec![m_code(Some(20), Some(T0 + 300_000))],
            Provider::Kimi,
            T0 + 900,
        );
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 1_000, true))
                .as_deref(),
            Some("k2"),
            "存在健康有效窗口后 provisional 应按策略重选到健康 Key"
        );
        assert!(!p.mapping_is_provisional("e", &body, "m"));
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 2_000, true))
                .as_deref(),
            Some("k2")
        );
    }

    #[test]
    fn p1pr_unit_provisional_exhausted_or_cooldown_invalidated_never_falls_back_unusable() {
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let body = json!({"prompt_cache_key": "p1pr-exhaust"});

        let mut p = KeyPoolState::new();
        assert_eq!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0, true))
                .as_deref(),
            Some("k1")
        );
        put(
            &mut p,
            "k1",
            vec![m_code(Some(100), Some(T0 + 500_000))],
            Provider::Kimi,
            T0 + 1_000,
        );
        put(
            &mut p,
            "k2",
            vec![m_code(Some(100), Some(T0 + 500_000))],
            Provider::Kimi,
            T0 + 1_000,
        );
        assert!(
            p.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 2_000, true))
                .is_none(),
            "全部耗尽时不得回退临时映射的不可用 Key"
        );

        let mut p2 = KeyPoolState::new();
        assert_eq!(
            p2.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0, true))
                .as_deref(),
            Some("k1")
        );
        put(
            &mut p2,
            "k2",
            vec![m_code(Some(30), Some(T0 + 300_000))],
            Provider::Kimi,
            T0 + 500,
        );
        p2.record_quota_cooldown("e", "k1", WindowKind::MonthCode, T0 + 600);
        assert_eq!(
            p2.select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 700, true))
                .as_deref(),
            Some("k2")
        );
        p2.record_quota_cooldown("e", "k2", WindowKind::MonthCode, T0 + 800);
        assert!(p2
            .select_key(&spq(Provider::Kimi, &keys, &cfg, &body, T0 + 900, true))
            .is_none());
    }
    #[test]
    fn p1cc_cooldown_no_reset_requires_strictly_later_success_and_seq() {
        let now = T0 + 1_000_000i64;
        // 1) Kimi 仅 month 窗口 + 无 reset 冷却：旧观测迟到（seq 前进但 fetched_at_ms 早于冷却）不解除。
        let mut p = KeyPoolState::new();
        p.put_snapshot(
            "e",
            "k1",
            vec![row("月总额度", Some(2_592_000), Some(20), None)],
            "ok".to_string(),
            Some(now),
            Provider::Kimi,
            now,
        );
        let set_ms = now + 100;
        p.record_quota_cooldown("e", "k1", WindowKind::Month, set_ms);
        assert!(p.key_has_active_cooldown("e", "k1", set_ms + 1));

        // 原子发布晚到的旧观测：fetched_at_ms = now+50 < set_ms，但 seq 从 1 前进到 2 —— 仍必须冷却！
        p.put_snapshot(
            "e",
            "k1",
            vec![row("月总额度", Some(2_592_000), Some(20), None)],
            "ok".to_string(),
            Some(now + 50),
            Provider::Kimi,
            set_ms + 1,
        );
        assert!(
            p.key_has_active_cooldown("e", "k1", set_ms + 2),
            "早于冷却写入时刻的旧快照即使 seq 前进也不得解除冷却"
        );

        // 同毫秒观测（fetched_at_ms == set_ms）：仍冷却。
        p.put_snapshot(
            "e",
            "k1",
            vec![row("月总额度", Some(2_592_000), Some(20), None)],
            "ok".to_string(),
            Some(set_ms),
            Provider::Kimi,
            set_ms + 3,
        );
        assert!(
            p.key_has_active_cooldown("e", "k1", set_ms + 3),
            "同毫秒成功观测仍须保持冷却（严格 > 才解除）"
        );

        // 失败快照（fetched_at_ms=None）：不解除。
        p.put_snapshot(
            "e",
            "k1",
            Vec::new(),
            "查询失败".to_string(),
            None,
            Provider::Kimi,
            set_ms + 4,
        );
        assert!(p.key_has_active_cooldown("e", "k1", set_ms + 5));

        // 严格晚于 set_ms 的成功（Kimi 仅 month）：解除冷却。
        p.put_snapshot(
            "e",
            "k1",
            vec![row("月总额度", Some(2_592_000), Some(30), None)],
            "ok".to_string(),
            Some(set_ms + 1),
            Provider::Kimi,
            set_ms + 6,
        );
        assert!(
            !p.key_has_active_cooldown("e", "k1", set_ms + 7),
            "严格晚于冷却时刻的后续成功快照应解除冷却（Kimi 仅 month 可恢复）"
        );

        // 2) GLM 仅 5h 窗口后续成功恢复（不受额外窗口限制）。
        let mut g = KeyPoolState::new();
        g.put_snapshot(
            "e",
            "g1",
            vec![h5(Some(20), None)],
            "ok".to_string(),
            Some(now),
            Provider::Glm,
            now,
        );
        g.record_quota_cooldown("e", "g1", WindowKind::FiveHour, now + 10);
        assert!(g.key_has_active_cooldown("e", "g1", now + 11));
        g.put_snapshot(
            "e",
            "g1",
            vec![h5(Some(30), None)],
            "ok".to_string(),
            Some(now + 11),
            Provider::Glm,
            now + 12,
        );
        assert!(
            !g.key_has_active_cooldown("e", "g1", now + 13),
            "GLM 仅 5h 的严格更晚成功快照必须能解除冷却"
        );

        // 3) reset 到期冷却分支不受因果时间规则影响。
        let mut r = KeyPoolState::new();
        r.put_snapshot(
            "e",
            "r1",
            vec![h5(Some(90), Some(now + 50_000))],
            "ok".to_string(),
            Some(now),
            Provider::Glm,
            now,
        );
        r.record_quota_cooldown("e", "r1", WindowKind::FiveHour, now + 1);
        assert!(r.cooldown_active("e", "r1", WindowKind::FiveHour, now + 100));
        assert!(!r.cooldown_active("e", "r1", WindowKind::FiveHour, now + 50_001));
    }
    fn p12_glm_rows(
        m_pct: i64,
        m_reset: Option<i64>,
        h_pct: i64,
        h_reset: Option<i64>,
    ) -> Vec<QuotaRow> {
        vec![m_total(Some(m_pct), m_reset), h5(Some(h_pct), h_reset)]
    }

    #[test]
    fn p12_normal_key2_5h_exhausted_switches_directly_to_key1_no_oscillation() {
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let body = json!({"prompt_cache_key": "p12-sess-a"});
        let mut p = KeyPoolState::new();
        // 初始 k2 月 reset 更近，普通（非 provisional）映射建立在 k2 上。
        put(
            &mut p,
            "k1",
            p12_glm_rows(20, Some(T0 + 900_000), 10, Some(T0 + 3_600_000)),
            Provider::Glm,
            T0,
        );
        put(
            &mut p,
            "k2",
            p12_glm_rows(20, Some(T0 + 200_000), 10, Some(T0 + 3_600_000)),
            Provider::Glm,
            T0,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body, T0))
                .as_deref(),
            Some("k2")
        );
        assert!(
            !p.mapping_is_provisional("e", &body, "m"),
            "已有证据映射应为普通映射"
        );

        // k2 5h 已知耗尽且 reset 未到（月窗口仍有余），k1 健康且月 reset 合格。
        put(
            &mut p,
            "k2",
            p12_glm_rows(20, Some(T0 + 200_000), 100, Some(T0 + 1_800_000)),
            Provider::Glm,
            T0 + 5_000,
        );
        put(
            &mut p,
            "k1",
            p12_glm_rows(20, Some(T0 + 500_000), 10, Some(T0 + 3_600_000)),
            Provider::Glm,
            T0 + 5_000,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body, T0 + 10_000))
                .as_deref(),
            Some("k1"),
            "普通 Key2 映射在 Key2 5h 已知耗尽时必须下一次直接切到 Key1"
        );
        assert!(!p.mapping_is_provisional("e", &body, "m"));

        // 第三次及后续普通快照波动（即使 k2 恢复且排名更优）保持 k1，不反复切换。
        put(
            &mut p,
            "k2",
            p12_glm_rows(10, Some(T0 + 100_000), 5, Some(T0 + 3_600_000)),
            Provider::Glm,
            T0 + 20_000,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body, T0 + 30_000))
                .as_deref(),
            Some("k1"),
            "切到健康 k1 后形成新普通粘性，不因他 Key 恢复更优而振荡"
        );
    }

    #[test]
    fn p12_healthy_normal_sticky_keeps_key_while_new_session_picks_best() {
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let b1 = json!({"prompt_cache_key": "p12-h-s1"});
        let b2 = json!({"prompt_cache_key": "p12-h-s2"});
        let mut p = KeyPoolState::new();
        put(
            &mut p,
            "k1",
            p12_glm_rows(30, Some(T0 + 200_000), 10, Some(T0 + 3_600_000)),
            Provider::Glm,
            T0,
        );
        put(
            &mut p,
            "k2",
            p12_glm_rows(30, Some(T0 + 900_000), 10, Some(T0 + 3_600_000)),
            Provider::Glm,
            T0,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &b1, T0))
                .as_deref(),
            Some("k1")
        );
        // k2 月 reset 变得更近、比例更高：健康 k1 仍保持。
        put(
            &mut p,
            "k2",
            p12_glm_rows(10, Some(T0 + 100_000), 5, Some(T0 + 3_600_000)),
            Provider::Glm,
            T0 + 1_000,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &b1, T0 + 2_000))
                .as_deref(),
            Some("k1"),
            "健康普通映射在 k1 仍合格时保持粘性"
        );
        // 新会话与 30min 空闲正常重选仍按策略选当时最优 k2。
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &b2, T0 + 3_000))
                .as_deref(),
            Some("k2"),
            "新会话按策略选当前最优 k2"
        );
        assert_eq!(
            p.select_key(&sp(
                Provider::Glm,
                &keys,
                &cfg,
                &b1,
                T0 + 2_000 + IDLE_RESELECT_MS
            ))
            .as_deref(),
            Some("k2"),
            "30min 空闲重选仍按策略选最优 k2"
        );
    }

    #[test]
    fn p12_each_exhaust_window_and_cooldown_invalidates_but_reset_passed_unknown_do_not() {
        // 月耗尽（Glm month）使 k1 旧普通映射失效。
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let mut p = KeyPoolState::new();
        let body_m = json!({"prompt_cache_key": "p12-m-exh"});
        put(
            &mut p,
            "k1",
            p12_glm_rows(10, Some(T0 + 5_000_000), 10, Some(T0 + 3_600_000)),
            Provider::Glm,
            T0,
        );
        put(
            &mut p,
            "k2",
            p12_glm_rows(50, Some(T0 + 9_000_000), 10, Some(T0 + 3_600_000)),
            Provider::Glm,
            T0,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body_m, T0))
                .as_deref(),
            Some("k1")
        );
        put(
            &mut p,
            "k1",
            vec![m_total(Some(100), Some(T0 + 2_000_000))],
            Provider::Glm,
            T0 + 1_000,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body_m, T0 + 2_000))
                .as_deref(),
            Some("k2"),
            "月已知耗尽应使 k1 旧映射失效"
        );

        // 周耗尽（非 Kimi Glm week）。
        let mut p = KeyPoolState::new();
        let body_w = json!({"prompt_cache_key": "p12-w-exh"});
        put(
            &mut p,
            "k1",
            vec![wk(Some(20), Some(T0 + 5_000_000))],
            Provider::Glm,
            T0,
        );
        put(
            &mut p,
            "k2",
            vec![wk(Some(50), Some(T0 + 9_000_000))],
            Provider::Glm,
            T0,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body_w, T0))
                .as_deref(),
            Some("k1")
        );
        put(
            &mut p,
            "k1",
            vec![wk(Some(100), Some(T0 + 2_000_000))],
            Provider::Glm,
            T0 + 1_000,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body_w, T0 + 2_000))
                .as_deref(),
            Some("k2"),
            "周已知耗尽应使非 Kimi 的 k1 旧映射失效"
        );

        // 5h 耗尽。
        let mut p = KeyPoolState::new();
        let body_h = json!({"prompt_cache_key": "p12-h-exh"});
        put(
            &mut p,
            "k1",
            vec![h5(Some(10), Some(T0 + 3_600_000))],
            Provider::Glm,
            T0,
        );
        put(
            &mut p,
            "k2",
            vec![h5(Some(50), Some(T0 + 3_600_000))],
            Provider::Glm,
            T0,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body_h, T0))
                .as_deref(),
            Some("k1")
        );
        put(
            &mut p,
            "k1",
            vec![h5(Some(100), Some(T0 + 3_600_000))],
            Provider::Glm,
            T0 + 1_000,
        );
        assert_eq!(
            p.select_key(&sp(Provider::Glm, &keys, &cfg, &body_h, T0 + 2_000))
                .as_deref(),
            Some("k2"),
            "5h 已知耗尽应使 k1 旧映射失效"
        );

        // 冷却使 k1 旧映射失效（k2 健康未知可选）。
        let mut pc = KeyPoolState::new();
        let body_c = json!({"prompt_cache_key": "p12-cool"});
        put(
            &mut pc,
            "k1",
            vec![h5(Some(10), Some(T0 + 3_600_000))],
            Provider::Glm,
            T0,
        );
        assert_eq!(
            pc.select_key(&sp(Provider::Glm, &keys, &cfg, &body_c, T0))
                .as_deref(),
            Some("k1")
        );
        pc.record_quota_cooldown("e", "k1", WindowKind::FiveHour, T0 + 1_000);
        assert_eq!(
            pc.select_key(&sp(Provider::Glm, &keys, &cfg, &body_c, T0 + 2_000))
                .as_deref(),
            Some("k2"),
            "冷却应使 k1 旧映射失效并选剩余 k2"
        );

        // reset 已过与未知快照不得误判耗尽（k1 普通映射继续保持）。
        let mut pr = KeyPoolState::new();
        let body_r = json!({"prompt_cache_key": "p12-reset-passed"});
        put(
            &mut pr,
            "k1",
            vec![
                m_total(Some(20), Some(T0 + 5_000_000)),
                h5(Some(20), Some(T0 + 3_600_000)),
            ],
            Provider::Glm,
            T0,
        );
        assert_eq!(
            pr.select_key(&sp(Provider::Glm, &keys, &cfg, &body_r, T0))
                .as_deref(),
            Some("k1")
        );
        put(
            &mut pr,
            "k1",
            vec![m_total(Some(100), Some(T0 - 1_000))],
            Provider::Glm,
            T0 + 1_000,
        );
        assert_eq!(
            pr.select_key(&sp(Provider::Glm, &keys, &cfg, &body_r, T0 + 2_000))
                .as_deref(),
            Some("k1"),
            "月 pct=100 但 reset 已过不得误判耗尽"
        );
        put(
            &mut pr,
            "k1",
            vec![h5(Some(100), Some(T0 - 1_000))],
            Provider::Glm,
            T0 + 3_000,
        );
        assert_eq!(
            pr.select_key(&sp(Provider::Glm, &keys, &cfg, &body_r, T0 + 4_000))
                .as_deref(),
            Some("k1"),
            "5h pct=100 但 reset 已过不得误判耗尽"
        );
        let mut pu = KeyPoolState::new();
        let body_u = json!({"prompt_cache_key": "p12-unknown"});
        put(
            &mut pu,
            "k1",
            vec![h5(Some(20), Some(T0 + 3_600_000))],
            Provider::Glm,
            T0,
        );
        assert_eq!(
            pu.select_key(&sp(Provider::Glm, &keys, &cfg, &body_u, T0))
                .as_deref(),
            Some("k1")
        );
        put(
            &mut pu,
            "k1",
            vec![h5(None, Some(T0 + 3_600_000))],
            Provider::Glm,
            T0 + 1_000,
        );
        assert_eq!(
            pu.select_key(&sp(Provider::Glm, &keys, &cfg, &body_u, T0 + 2_000))
                .as_deref(),
            Some("k1"),
            "未知快照（pct=None）不得误判耗尽"
        );

        // 全部候选不合格返回 None（fail closed）。
        let mut pa = KeyPoolState::new();
        let body_a = json!({"prompt_cache_key": "p12-all-unavail"});
        assert_eq!(
            pa.select_key(&sp(Provider::Glm, &keys, &cfg, &body_a, T0))
                .as_deref(),
            Some("k1")
        );
        put(
            &mut pa,
            "k1",
            vec![h5(Some(100), Some(T0 + 3_600_000))],
            Provider::Glm,
            T0 + 1_000,
        );
        put(
            &mut pa,
            "k2",
            vec![h5(Some(100), Some(T0 + 3_600_000))],
            Provider::Glm,
            T0 + 1_000,
        );
        assert_eq!(
            pa.select_key(&sp(Provider::Glm, &keys, &cfg, &body_a, T0 + 2_000)),
            None,
            "全部已知耗尽时 select_key 必须返回 None"
        );
    }
    fn put_bal(
        pool: &mut KeyPoolState,
        kid: &str,
        amount: f64,
        currency: &str,
        available: Option<bool>,
        now: i64,
    ) {
        pool.put_snapshot(
            "e",
            kid,
            Vec::new(),
            "ok".to_string(),
            Some(now),
            Provider::DeepSeek,
            now,
        );
        pool.set_snapshot_balance(
            "e",
            kid,
            Some(BalanceInfo {
                amount,
                currency: currency.to_ascii_uppercase(),
                available,
            }),
        );
    }

    fn ds_params<'a>(
        keys: &'a [EntryKeyMeta],
        configured: &'a HashSet<String>,
        body: &'a Value,
        now: i64,
        quota_expected: bool,
    ) -> SelectParams<'a> {
        spq(
            Provider::DeepSeek,
            keys,
            configured,
            body,
            now,
            quota_expected,
        )
    }

    #[test]
    fn ds_balance_unknown_never_parsed_from_detail_and_failure_preserves() {
        let mut pool = KeyPoolState::new();
        let fake_row = QuotaRow {
            label: "余额".to_string(),
            pct: None,
            reset: None,
            reset_at_ms: None,
            window_secs: None,
            detail: Some("¥999.00".to_string()),
        };
        pool.put_snapshot(
            "e",
            "k1",
            vec![fake_row],
            "ok".to_string(),
            Some(T0),
            Provider::DeepSeek,
            T0,
        );
        assert!(
            pool.snapshot("e", "k1").unwrap().balance.is_none(),
            "不得从 QuotaRow.detail 展示文本反推结构化余额"
        );

        assert!(pool.put_snapshot_if_generation(
            "e",
            "k1",
            0,
            Vec::new(),
            "ok".to_string(),
            Some(T0),
            Provider::DeepSeek,
            T0,
            Some("ds-q"),
        ));
        pool.set_snapshot_balance(
            "e",
            "k1",
            Some(BalanceInfo {
                amount: 88.5,
                currency: "CNY".to_string(),
                available: Some(true),
            }),
        );
        // 同查询失败：保留上次成功余额与观测时间。
        assert!(pool.put_snapshot_if_generation(
            "e",
            "k1",
            0,
            Vec::new(),
            "查询失败：timeout".to_string(),
            None,
            Provider::DeepSeek,
            T0 + 1000,
            Some("ds-q"),
        ));
        let snap = pool.snapshot("e", "k1").unwrap();
        assert_eq!(snap.fetched_at_ms, Some(T0));
        assert_eq!(snap.balance.as_ref().map(|b| b.amount), Some(88.5));

        // 查询目标改变后失败：不沿用旧查询余额。
        assert!(pool.put_snapshot_if_generation(
            "e",
            "k1",
            0,
            Vec::new(),
            "查询失败：timeout".to_string(),
            None,
            Provider::DeepSeek,
            T0 + 2000,
            Some("ds-q2"),
        ));
        assert!(pool.snapshot("e", "k1").unwrap().balance.is_none());
        // 非成功快照拒绝写入余额证据。
        pool.set_snapshot_balance(
            "e",
            "k1",
            Some(BalanceInfo {
                amount: 12.0,
                currency: "CNY".to_string(),
                available: Some(true),
            }),
        );
        assert!(pool.snapshot("e", "k1").unwrap().balance.is_none());
    }

    #[test]
    fn ds_balance_new_selection_max_and_sticky_smaller_kept() {
        let mut pool = KeyPoolState::new();
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        put_bal(&mut pool, "k1", 50.0, "CNY", Some(true), T0);
        put_bal(&mut pool, "k2", 300.0, "CNY", Some(true), T0);

        let b1 = json!({"prompt_cache_key": "ds-max-s1"});
        assert_eq!(
            pool.select_key(&ds_params(&keys, &cfg, &b1, T0, true)),
            Some("k2".to_string()),
            "新选择余额大者优先（即使 priority 数字更大）"
        );
        assert!(
            !pool.mapping_is_provisional("e", &b1, "m"),
            "已有有效余额证据应建正常映射"
        );

        // k1 变为更大余额，但健康 k2 粘性不变。
        put_bal(&mut pool, "k1", 500.0, "CNY", Some(true), T0 + 100);
        assert_eq!(
            pool.select_key(&ds_params(&keys, &cfg, &b1, T0 + 200, true)),
            Some("k2".to_string()),
            "健康小余额映射不因另一把大余额 Key 切换"
        );

        // 新会话按当前最大余额选择。
        let b2 = json!({"prompt_cache_key": "ds-max-s2"});
        assert_eq!(
            pool.select_key(&ds_params(&keys, &cfg, &b2, T0 + 300, true)),
            Some("k1".to_string()),
            "新会话选择当前最大余额 Key"
        );
    }

    #[test]
    fn ds_balance_eligibility_zero_unavailable_and_all_none() {
        let mut pool = KeyPoolState::new();
        let keys = [km("k1", 0, true), km("k2", 1, true), km("k3", 2, true)];
        let cfg = cfg_all(&["k1", "k2", "k3"]);
        put_bal(&mut pool, "k1", 80.0, "CNY", Some(true), T0);
        put_bal(&mut pool, "k2", 200.0, "CNY", Some(true), T0);
        put_bal(&mut pool, "k3", 120.0, "CNY", Some(true), T0);

        let body = json!({"prompt_cache_key": "ds-elig-s"});
        pool.commit_mapping("e", "m", &body, "k1", T0);
        assert_eq!(
            pool.select_key(&ds_params(&keys, &cfg, &body, T0 + 10, true)),
            Some("k1".to_string())
        );

        // available=false（即使 amount>0）使当前映射失效 -> 选剩余最大余额 k2(200)。
        put_bal(&mut pool, "k1", 80.0, "CNY", Some(false), T0 + 20);
        assert_eq!(
            pool.select_key(&ds_params(&keys, &cfg, &body, T0 + 30, true)),
            Some("k2".to_string()),
            "available=false 必须排除当前映射并选下一把最大可用余额"
        );

        // 余额 <=0 使 k2 失效 -> 选 k3(120)。
        put_bal(&mut pool, "k2", 0.0, "CNY", Some(true), T0 + 40);
        assert_eq!(
            pool.select_key(&ds_params(&keys, &cfg, &body, T0 + 50, true)),
            Some("k3".to_string()),
            "余额为 0 必须排除并切到下一把可用余额"
        );

        // k3 负余额也不可用，全部不可用 -> None（select_key 与 select_backup 均 fail closed）。
        put_bal(&mut pool, "k3", -1.0, "CNY", Some(true), T0 + 60);
        assert_eq!(
            pool.select_key(&ds_params(&keys, &cfg, &body, T0 + 70, true)),
            None
        );
        assert_eq!(
            pool.select_backup(
                &ds_params(&keys, &cfg, &body, T0 + 70, true),
                &HashSet::new()
            ),
            None
        );

        // available=None（字段缺失）不误判不可用；未知余额不当作 0。
        let keys2 = [km("k1", 1, true), km("k2", 0, true)];
        let cfg2 = cfg_all(&["k1", "k2"]);
        put_bal(&mut pool, "k1", 50.0, "CNY", None, T0 + 80);
        pool.set_snapshot_balance("e", "k2", None);
        let body2 = json!({"prompt_cache_key": "ds-avail-none"});
        assert_eq!(
            pool.select_key(&ds_params(&keys2, &cfg2, &body2, T0 + 90, true)),
            Some("k1".to_string()),
            "available 缺失不视为不可用；已知正余额排在未知余额前"
        );
    }

    #[test]
    fn ds_balance_unknown_keeps_sticky_and_provisional_lifecycle_and_no_query() {
        // A. 余额未知的健康映射不因另一把已知余额 Key 切换。
        let mut pool = KeyPoolState::new();
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        pool.put_snapshot(
            "e",
            "k1",
            Vec::new(),
            "ok".to_string(),
            Some(T0),
            Provider::DeepSeek,
            T0,
        );
        put_bal(&mut pool, "k2", 100.0, "CNY", Some(true), T0);
        let body_a = json!({"prompt_cache_key": "ds-unk-sticky"});
        pool.commit_mapping("e", "m", &body_a, "k1", T0);
        assert_eq!(
            pool.select_key(&ds_params(&keys, &cfg, &body_a, T0 + 10, true)),
            Some("k1".to_string()),
            "余额未知不等于 0，不能因此切换健康映射"
        );

        // B. 首次无快照 provisional -> 失败查询保持 provisional -> 成功快照后按余额纠正并转正。
        let mut pool2 = KeyPoolState::new();
        let body_b = json!({"prompt_cache_key": "ds-prov-lifecycle"});
        assert_eq!(
            pool2.select_key(&ds_params(&keys, &cfg, &body_b, T0, true)),
            Some("k1".to_string())
        );
        assert!(pool2.mapping_is_provisional("e", &body_b, "m"));
        pool2.put_snapshot(
            "e",
            "k1",
            Vec::new(),
            "查询失败".to_string(),
            None,
            Provider::DeepSeek,
            T0 + 100,
        );
        pool2.put_snapshot(
            "e",
            "k2",
            Vec::new(),
            "查询失败".to_string(),
            None,
            Provider::DeepSeek,
            T0 + 100,
        );
        assert_eq!(
            pool2.select_key(&ds_params(&keys, &cfg, &body_b, T0 + 200, true)),
            Some("k1".to_string())
        );
        assert!(
            pool2.mapping_is_provisional("e", &body_b, "m"),
            "失败查询不得解除 provisional"
        );
        put_bal(&mut pool2, "k1", 40.0, "CNY", Some(true), T0 + 300);
        put_bal(&mut pool2, "k2", 250.0, "CNY", Some(true), T0 + 300);
        assert_eq!(
            pool2.select_key(&ds_params(&keys, &cfg, &body_b, T0 + 400, true)),
            Some("k2".to_string()),
            "首轮有效余额快照后临时映射按最大余额纠正"
        );
        assert!(!pool2.mapping_is_provisional("e", &body_b, "m"));
        assert_eq!(
            pool2.select_key(&ds_params(&keys, &cfg, &body_b, T0 + 500, true)),
            Some("k2".to_string()),
            "转正后保持稳定粘性"
        );

        // C. 未配置/关闭查询（quota_expected=false）：不标 provisional，后续出现余额也不重选健康映射。
        let mut pool3 = KeyPoolState::new();
        let body_c = json!({"prompt_cache_key": "ds-no-query"});
        assert_eq!(
            pool3.select_key(&ds_params(&keys, &cfg, &body_c, T0, false)),
            Some("k1".to_string())
        );
        assert!(!pool3.mapping_is_provisional("e", &body_c, "m"));
        put_bal(&mut pool3, "k2", 500.0, "CNY", Some(true), T0 + 10);
        assert_eq!(
            pool3.select_key(&ds_params(&keys, &cfg, &body_c, T0 + 20, false)),
            Some("k1".to_string()),
            "未查询入口不误判余额、不按出现余额重选"
        );
    }

    #[test]
    fn ds_balance_multi_currency_no_cross_compare_and_fallback() {
        let mut pool = KeyPoolState::new();
        let keys = [
            km("k1", 0, true),
            km("k2", 1, true),
            km("k3", 2, true),
            km("k4", 3, true),
            km("k5", 4, true),
        ];
        let cfg = cfg_all(&["k1", "k2", "k3", "k4", "k5"]);
        put_bal(&mut pool, "k1", 50.0, "USD", Some(true), T0);
        put_bal(&mut pool, "k2", 500.0, "CNY", Some(true), T0);
        put_bal(&mut pool, "k3", 200.0, "CNY", Some(true), T0);

        // 1. 新选择用默认/优先 Key 币种作基准：k1(priority 0) 的 USD 为基准，CNY 500 不与 USD 50 直接比。
        let b1 = json!({"prompt_cache_key": "ds-ccy-s1"});
        assert_eq!(
            pool.select_key(&ds_params(&keys, &cfg, &b1, T0, true)),
            Some("k1".to_string()),
            "不同币种不得按数值大小直接排名，优先基准币种"
        );

        // 2. 当前映射币种（USD）仍存在于候选时优先沿用该币种。
        pool.commit_mapping("e", "m", &b1, "k1", T0);
        put_bal(&mut pool, "k4", 20.0, "USD", Some(true), T0);
        let excl_k1: HashSet<String> = ["k1".to_string()].into_iter().collect();
        assert_eq!(
            pool.select_backup(&ds_params(&keys, &cfg, &b1, T0 + 10, true), &excl_k1),
            Some("k4".to_string()),
            "当前映射币种 USD 仍有可用 Key 时优先沿用 USD，不选数值更大的 CNY"
        );

        // 3. 当前币种（USD）在候选中全部失效后：回退到剩余候选中优先 Key 的币种（CNY）再比余额。
        put_bal(&mut pool, "k4", 0.0, "USD", Some(true), T0 + 20);
        assert_eq!(
            pool.select_backup(&ds_params(&keys, &cfg, &b1, T0 + 30, true), &excl_k1),
            Some("k2".to_string()),
            "当前币种无合格候选时回退剩余优先币种并在该币种内选最大余额"
        );

        // 4. 多种非当前币种并存且不直接跨币种比数值：k3(CNY 200) 与 k5(EUR 5) 时，
        //    基准回退为 priority 更小者 k3 的 CNY（把 k3 priority 设为 1、EUR 设 priority 0 但 EUR 极小验证币种优先级）。
        pool.put_snapshot(
            "e",
            "k5",
            Vec::new(),
            "ok".into(),
            Some(T0),
            Provider::DeepSeek,
            T0,
        );
        pool.set_snapshot_balance(
            "e",
            "k5",
            Some(BalanceInfo {
                amount: 5.0,
                currency: "EUR".to_string(),
                available: Some(true),
            }),
        );
        let keys_eur = [
            km("k1", 0, true),
            km("k2", 9, true),
            km("k3", 2, true),
            km("k4", 3, true),
            km("k5", 1, true),
        ];
        let cfg_eur = cfg_all(&["k1", "k2", "k3", "k4", "k5"]);
        put_bal(&mut pool, "k2", 0.0, "CNY", Some(true), T0 + 40);
        // 剩余可用：k3(CNY 200, priority 2)、k5(EUR 5, priority 1)；当前 USD 不在候选。
        // 回退基准为 priority 最小候选 k5 的 EUR -> k5 胜出，绝不把 EUR 5 与 CNY 200 比数值选 CNY。
        assert_eq!(
            pool.select_backup(
                &ds_params(&keys_eur, &cfg_eur, &b1, T0 + 50, true),
                &excl_k1
            ),
            Some("k5".to_string()),
            "回退基准币种后不同币种不直接比数值"
        );
    }

    #[test]
    fn ds_balance_mode_separation_plan_and_deepseek_do_not_mix() {
        // Plan 侧（Kimi）：即使写入了 balance 字段也仍按月窗口策略，不看余额。
        let mut pool = KeyPoolState::new();
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        put(
            &mut pool,
            "k1",
            vec![m_code(Some(10), Some(T0 + 900_000))],
            Provider::Kimi,
            T0,
        );
        put(
            &mut pool,
            "k2",
            vec![m_code(Some(10), Some(T0 + 100_000))],
            Provider::Kimi,
            T0,
        );
        pool.set_snapshot_balance(
            "e",
            "k1",
            Some(BalanceInfo {
                amount: 9999.0,
                currency: "CNY".to_string(),
                available: Some(true),
            }),
        );
        pool.set_snapshot_balance(
            "e",
            "k2",
            Some(BalanceInfo {
                amount: 1.0,
                currency: "CNY".to_string(),
                available: Some(true),
            }),
        );
        let body = json!({"prompt_cache_key": "ds-mode-sep"});
        assert_eq!(
            pool.select_key(&sp(Provider::Kimi, &keys, &cfg, &body, T0)),
            Some("k2".to_string()),
            "Kimi 继续 Plan 月重置排序，忽略余额字段"
        );

        // DeepSeek 侧：即使快照带有 Plan 耗尽窗口，也只按余额模式判断资格。
        let mut dpool = KeyPoolState::new();
        put(
            &mut dpool,
            "k1",
            vec![m_code(Some(100), Some(T0 + 900_000))],
            Provider::DeepSeek,
            T0,
        );
        dpool.set_snapshot_balance(
            "e",
            "k1",
            Some(BalanceInfo {
                amount: 10.0,
                currency: "CNY".to_string(),
                available: Some(true),
            }),
        );
        assert_eq!(
            dpool.select_key(&sp(
                Provider::DeepSeek,
                &keys[..1],
                &cfg_all(&["k1"]),
                &body,
                T0
            )),
            Some("k1".to_string()),
            "DeepSeek 余额模式不受 Plan 窗口耗尽标记影响"
        );
    }

    #[test]
    fn ds_balance_error_classifier_strict_boundaries() {
        assert!(is_balance_insufficient_error(
            Provider::DeepSeek,
            402,
            b"anything"
        ));
        assert!(is_balance_insufficient_error(
            Provider::DeepSeek,
            400,
            br#"{"error":{"message":"Insufficient Balance"}}"#
        ));
        assert!(is_balance_insufficient_error(
            Provider::DeepSeek,
            429,
            "账户余额不足".as_bytes()
        ));
        assert!(is_balance_insufficient_error(
            Provider::DeepSeek,
            400,
            br#"{"error":{"code":"insufficient_balance"}}"#
        ));

        // 非 DeepSeek 路由 402 不命中。
        for p in [Provider::Kimi, Provider::Glm, Provider::Unknown] {
            assert!(!is_balance_insufficient_error(
                p,
                402,
                br#"{"error":{"message":"Insufficient Balance"}}"#
            ));
        }
        // 普通 400、RPM 429、401/403 即使文本含 balance 字样也不误判；5xx 不命中。
        assert!(!is_balance_insufficient_error(
            Provider::DeepSeek,
            400,
            br#"{"error":{"message":"invalid request"}}"#
        ));
        assert!(!is_balance_insufficient_error(
            Provider::DeepSeek,
            429,
            br#"{"error":{"message":"rate limit reached"}}"#
        ));
        assert!(!is_balance_insufficient_error(
            Provider::DeepSeek,
            401,
            b"insufficient balance"
        ));
        assert!(!is_balance_insufficient_error(
            Provider::DeepSeek,
            403,
            b"insufficient balance"
        ));
        assert!(!is_balance_insufficient_error(
            Provider::DeepSeek,
            500,
            b"insufficient balance"
        ));
        // 原套餐配额 429 判定本身不扩展 402。
        assert!(!is_quota_exhausted_error(402, b"insufficient_quota"));
    }
    #[test]
    fn reset_requal_unit_key2_reset_restores_candidacy_keeps_key1_and_allows_reselect() {
        let mut pool = KeyPoolState::new();
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let r_reset = T0 + 10_000;

        // 初始 Key2 健康且 5h reset 更近，映射先在 Key2。
        put(
            &mut pool,
            "k2",
            vec![h5(Some(20), Some(r_reset))],
            Provider::Glm,
            T0,
        );
        put(
            &mut pool,
            "k1",
            vec![h5(Some(20), Some(T0 + 3_600_000))],
            Provider::Glm,
            T0,
        );
        let body = json!({"prompt_cache_key": "reset-requal-s1"});
        pool.commit_mapping("e", "m", &body, "k2", T0);

        // Key2 5h 耗尽（reset 在 R）并记定时配额冷却 -> 健康 Key1 接管。
        put(
            &mut pool,
            "k2",
            vec![h5(Some(100), Some(r_reset))],
            Provider::Glm,
            T0 + 100,
        );
        pool.record_quota_cooldown("e", "k2", WindowKind::FiveHour, T0 + 100);
        assert_eq!(
            pool.select_key(&sp(Provider::Glm, &keys, &cfg, &body, T0 + 200)),
            Some("k1".to_string()),
            "Key2 5h 耗尽后应由健康 Key1 接管"
        );

        // now < reset：Key2 仍不可用。
        assert_eq!(
            pool.select_key(&sp(Provider::Glm, &keys, &cfg, &body, r_reset - 1)),
            Some("k1".to_string())
        );
        let excl_k1: HashSet<String> = ["k1".to_string()].into_iter().collect();
        assert_eq!(
            pool.select_backup(
                &sp(Provider::Glm, &keys, &cfg, &body, r_reset - 1),
                &excl_k1
            ),
            None,
            "now < reset 时 Key2 不得恢复候选资格"
        );

        // now == reset：Key2 恢复候选资格，但 Key1 健康保持不强制回切。
        assert_eq!(
            pool.select_key(&sp(Provider::Glm, &keys, &cfg, &body, r_reset)),
            Some("k1".to_string()),
            "reset 到期只解除失效，不强制回切健康 Key1"
        );
        assert_eq!(
            pool.select_backup(&sp(Provider::Glm, &keys, &cfg, &body, r_reset), &excl_k1),
            Some("k2".to_string()),
            "reset 到期后下一请求即恢复 Key2 候选资格（不等 30min IDLE）"
        );

        // now > reset：仍保持 Key1，Key2 仍在候选中。
        assert_eq!(
            pool.select_key(&sp(Provider::Glm, &keys, &cfg, &body, r_reset + 1)),
            Some("k1".to_string())
        );
        assert_eq!(
            pool.select_backup(
                &sp(Provider::Glm, &keys, &cfg, &body, r_reset + 1),
                &excl_k1
            ),
            Some("k2".to_string())
        );

        // 当前 Key1 失效（远未满 30min）：立即改选已恢复的 Key2。
        put(
            &mut pool,
            "k1",
            vec![h5(Some(100), Some(T0 + 3_600_000))],
            Provider::Glm,
            r_reset + 50,
        );
        assert_eq!(
            pool.select_key(&sp(Provider::Glm, &keys, &cfg, &body, r_reset + 60)),
            Some("k2".to_string()),
            "当前 Key1 失效时应立即选到已恢复 Key2，不等 IDLE"
        );

        // 新映射在 Key1 失效时同样可选中已恢复 Key2。
        let body_new = json!({"prompt_cache_key": "reset-requal-new"});
        assert_eq!(
            pool.select_key(&sp(Provider::Glm, &keys, &cfg, &body_new, r_reset + 70)),
            Some("k2".to_string())
        );

        // 新轮快照确认恢复用量后，新会话按策略可选中 Key2。
        put(
            &mut pool,
            "k1",
            vec![h5(Some(80), Some(r_reset + 1_000_000))],
            Provider::Glm,
            r_reset + 100,
        );
        put(
            &mut pool,
            "k2",
            vec![h5(Some(10), Some(r_reset + 500_000))],
            Provider::Glm,
            r_reset + 100,
        );
        let body_b3 = json!({"prompt_cache_key": "reset-requal-b3"});
        assert_eq!(
            pool.select_key(&sp(Provider::Glm, &keys, &cfg, &body_b3, r_reset + 150)),
            Some("k2".to_string()),
            "新会话按策略排序可选中已恢复且更优的 Key2"
        );

        // 30min 空闲边界：未满空闲不重排健康 Key1，满空闲按策略重选到更优 Key2。
        let body_idle = json!({"prompt_cache_key": "reset-requal-idle"});
        let t_idle = r_reset + 1_000;
        put(
            &mut pool,
            "k1",
            vec![h5(Some(80), Some(t_idle + 2_700_000))],
            Provider::Glm,
            t_idle,
        );
        put(
            &mut pool,
            "k2",
            vec![h5(Some(10), Some(t_idle + 1_900_000))],
            Provider::Glm,
            t_idle,
        );
        // 两个独立会话分别验证：粘性命中会刷新 lastUsedAt，故不能用前一次探测结果去测同一会话的下一个空闲点。
        let body_idle_pre = json!({"prompt_cache_key": "reset-requal-idle-pre"});
        pool.commit_mapping("e", "m", &body_idle_pre, "k1", t_idle);
        assert_eq!(
            pool.select_key(&sp(
                Provider::Glm,
                &keys,
                &cfg,
                &body_idle_pre,
                t_idle + IDLE_RESELECT_MS - 1,
            )),
            Some("k1".to_string()),
            "未满 30min 空闲不得因其他 Key 更优重排"
        );
        pool.commit_mapping("e", "m", &body_idle, "k1", t_idle);
        assert_eq!(
            pool.select_key(&sp(
                Provider::Glm,
                &keys,
                &cfg,
                &body_idle,
                t_idle + IDLE_RESELECT_MS,
            )),
            Some("k2".to_string()),
            "满 30min 空闲重选时按策略可选中已恢复 Key2"
        );
    }

    #[test]
    fn reset_requal_unit_boundaries_missing_unknown_failed_old_round_and_gen() {
        let mut pool = KeyPoolState::new();
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let r_reset = T0 + 5_000;

        put(
            &mut pool,
            "k2",
            vec![h5(Some(100), Some(r_reset))],
            Provider::Glm,
            T0,
        );
        pool.record_quota_cooldown("e", "k2", WindowKind::FiveHour, T0);

        let eff_at = |now: i64| {
            effective_windows(pool.snapshot("e", "k2").unwrap(), now)
                .into_iter()
                .find(|w| w.kind == WindowKind::FiveHour)
                .unwrap()
        };
        assert!(eff_at(r_reset - 1).exhausted);
        assert!(!eff_at(r_reset).exhausted);
        assert_eq!(eff_at(r_reset).remaining_ratio, None);
        assert!(!eff_at(r_reset + 1).exhausted);
        assert_eq!(eff_at(r_reset + 1).remaining_ratio, None);

        assert!(pool.key_has_active_cooldown("e", "k2", r_reset - 1));
        assert!(
            !pool.key_has_active_cooldown("e", "k2", r_reset),
            "now == reset 冷却与窗口同边界解除"
        );
        assert!(!pool.key_has_active_cooldown("e", "k2", r_reset + 1));

        // 失败快照不阻止 resetAt 到期恢复；恢复前仍不误判可用。
        pool.put_snapshot(
            "e",
            "k2",
            Vec::new(),
            "查询失败：timeout".to_string(),
            None,
            Provider::Glm,
            r_reset - 100,
        );
        let excl_k1: HashSet<String> = ["k1".to_string()].into_iter().collect();
        assert_eq!(
            pool.select_backup(
                &sp(
                    Provider::Glm,
                    &keys,
                    &cfg,
                    &json!({"prompt_cache_key":"b-now"}),
                    r_reset - 1
                ),
                &excl_k1
            ),
            None
        );
        assert_eq!(
            pool.select_backup(
                &sp(
                    Provider::Glm,
                    &keys,
                    &cfg,
                    &json!({"prompt_cache_key":"b-now"}),
                    r_reset
                ),
                &excl_k1
            ),
            Some("k2".to_string()),
            "失败/旧快照不得让 resetAt 已到的 Key 永久失效"
        );

        // 缺失快照、未知 pct 快照、空窗口快照均不误判耗尽。
        let mut p_missing = KeyPoolState::new();
        assert_eq!(
            p_missing.select_backup(
                &sp(Provider::Glm, &keys, &cfg, &json!({}), T0),
                &HashSet::new()
            ),
            Some("k1".to_string())
        );
        assert_eq!(
            p_missing.select_backup(
                &sp(Provider::Glm, &keys, &cfg, &json!({}), T0),
                &HashSet::from(["k1".to_string()])
            ),
            Some("k2".to_string()),
            "缺失快照的 Key2 不应被判耗尽排除"
        );
        put(
            &mut p_missing,
            "k2",
            vec![h5(None, Some(T0 + 50_000))],
            Provider::Glm,
            T0,
        );
        assert_eq!(
            p_missing.select_backup(
                &sp(Provider::Glm, &keys, &cfg, &json!({}), T0),
                &HashSet::from(["k1".to_string()])
            ),
            Some("k2".to_string()),
            "pct 未知的未来 reset 窗口不得误判耗尽"
        );
        put(&mut p_missing, "k2", Vec::new(), Provider::Glm, T0);
        assert_eq!(
            p_missing.select_backup(
                &sp(Provider::Glm, &keys, &cfg, &json!({}), T0),
                &HashSet::from(["k1".to_string()])
            ),
            Some("k2".to_string()),
            "成功空窗口结果不得误判耗尽"
        );

        // 无 reset 冷却仍按原规则：失败轮询不解除，更晚成功快照才解除。
        let mut p_cd = KeyPoolState::new();
        put(
            &mut p_cd,
            "k2",
            vec![h5(Some(100), None)],
            Provider::Glm,
            T0,
        );
        p_cd.record_quota_cooldown("e", "k2", WindowKind::FiveHour, T0);
        p_cd.put_snapshot(
            "e",
            "k2",
            Vec::new(),
            "查询失败".into(),
            None,
            Provider::Glm,
            T0 + 100,
        );
        assert_eq!(
            p_cd.select_backup(
                &sp(
                    Provider::Glm,
                    &keys[1..],
                    &cfg_all(&["k2"]),
                    &json!({}),
                    T0 + 200
                ),
                &HashSet::new()
            ),
            None,
            "无 reset 冷却下仅候选 k2 时失败轮询不解除冷却，k2 仍不可选"
        );
        assert!(p_cd.key_has_active_cooldown("e", "k2", T0 + 200));
        put(
            &mut p_cd,
            "k2",
            vec![h5(Some(50), None)],
            Provider::Glm,
            T0 + 300,
        );
        assert!(
            !p_cd.key_has_active_cooldown("e", "k2", T0 + 301),
            "更晚成功快照正常解除无 reset 冷却"
        );

        // 旧轮次与旧代次拒绝覆盖已恢复状态。
        let r1 = pool.begin_poll_round("e");
        let r2 = pool.begin_poll_round("e");
        assert!(pool.commit_poll_round("e", r2, |p| {
            p.put_snapshot(
                "e",
                "k2",
                vec![h5(Some(10), Some(r_reset + 50_000))],
                "ok".into(),
                Some(r_reset + 200),
                Provider::Glm,
                r_reset + 200,
            );
        }));
        assert!(
            !pool.commit_poll_round("e", r1, |p| {
                p.put_snapshot(
                    "e",
                    "k2",
                    vec![h5(Some(100), Some(r_reset + 50_000))],
                    "ok".into(),
                    Some(r_reset + 210),
                    Provider::Glm,
                    r_reset + 210,
                );
            }),
            "旧轮次不得覆盖新完成轮次"
        );
        assert!(
            !pool
                .snapshot("e", "k2")
                .unwrap()
                .windows
                .iter()
                .any(|w| w.exhausted),
            "旧轮未把已恢复 Key 打回耗尽"
        );

        let old_gen = pool.key_generation("e", "k2");
        pool.invalidate_credential("e", "k2");
        assert!(!pool.put_snapshot_if_generation(
            "e",
            "k2",
            old_gen,
            vec![h5(Some(100), Some(r_reset + 50_000))],
            "ok".into(),
            Some(r_reset + 300),
            Provider::Glm,
            r_reset + 300,
            None,
        ));
    }

    #[test]
    fn reset_requal_unit_all_unavailable_kimi_no_week_and_balance_untouched() {
        let mut pool = KeyPoolState::new();
        let keys = [km("k1", 0, true), km("k2", 1, true)];
        let cfg = cfg_all(&["k1", "k2"]);
        let r_reset = T0 + 50_000;
        put(
            &mut pool,
            "k1",
            vec![h5(Some(100), Some(r_reset))],
            Provider::Glm,
            T0,
        );
        put(
            &mut pool,
            "k2",
            vec![h5(Some(100), Some(r_reset))],
            Provider::Glm,
            T0,
        );
        pool.record_quota_cooldown("e", "k1", WindowKind::FiveHour, T0);
        pool.record_quota_cooldown("e", "k2", WindowKind::FiveHour, T0);
        let body = json!({"prompt_cache_key": "reset-all-out"});
        assert_eq!(
            pool.select_key(&sp(Provider::Glm, &keys, &cfg, &body, T0 + 1)),
            None
        );
        assert_eq!(
            pool.select_backup(
                &sp(Provider::Glm, &keys, &cfg, &body, T0 + 1),
                &HashSet::new()
            ),
            None,
            "全部候选不可用仍返回 None"
        );

        // Kimi 周额度不使用：即使响应带 100% 周行也不生成 week 窗口、不排除 Key。
        let mut kp = KeyPoolState::new();
        put(
            &mut kp,
            "k1",
            vec![row(
                "周额度",
                Some(604_800),
                Some(100),
                Some(T0 + 9_999_999),
            )],
            Provider::Kimi,
            T0,
        );
        assert!(
            !kp.snapshot("e", "k1")
                .unwrap()
                .windows
                .iter()
                .any(|w| w.kind == WindowKind::Week),
            "Kimi 不生成 week 窗口"
        );
        assert_eq!(
            kp.select_key(&sp(
                Provider::Kimi,
                &keys[..1],
                &cfg_all(&["k1"]),
                &body,
                T0 + 1
            )),
            Some("k1".to_string()),
            "Kimi 周额度不参与排除或排序"
        );

        // DeepSeek 余额模式不受 Plan resetAt 重评逻辑影响。
        let mut dp = KeyPoolState::new();
        put_bal(&mut dp, "k1", 20.0, "CNY", Some(true), T0);
        put_bal(&mut dp, "k2", 200.0, "CNY", Some(true), T0);
        let db = json!({"prompt_cache_key": "ds-reset-untouched"});
        assert_eq!(
            dp.select_key(&spq(Provider::DeepSeek, &keys, &cfg, &db, T0, true)),
            Some("k2".to_string())
        );
        put_bal(&mut dp, "k1", 500.0, "CNY", Some(true), r_reset);
        assert_eq!(
            dp.select_key(&spq(Provider::DeepSeek, &keys, &cfg, &db, r_reset, true)),
            Some("k2".to_string()),
            "DeepSeek 余额模式健康粘性不受任意时间推进影响"
        );
    }
}
