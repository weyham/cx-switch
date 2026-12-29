//! 任务最近使用 Key 备注名记录。
//!
//! 纪律边界：
//! - 只保存 Key 的展示备注名（`label`），绝不保存 API Key、掩码、请求正文或本机路径；
//! - 仅当请求体 `prompt_cache_key` / `conversation_id` 能完整解析为非空 UUID 时归属任务，
//!   其余稳定 ID（如 `sess-1`）一律不猜测归属；
//! - 由调用方在确认拿到上游响应（非连接失败）后写入最终使用的 Key label；
//! - 请求路径只更新内存小表并用容量为 1 的有界通道 `try_send` 非阻塞通知；单后台 worker
//!   按固定窗口去抖合并写盘（快照克隆后释放表锁再序列化与原子替换），退出前自动收尾 flush；
//! - 持久化在 CXS `data_dir` 下的独立 JSON，原子替换、损坏容错、条数有界；
//!   不读写 Codex 目录文件，也不依赖 Key 配置表（删除/停用 Key 不抹除历史记录）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::read_bounded_bytes;

/// 默认持久化文件名（位于 CXS `data_dir` 内）。
pub const DEFAULT_FILE_NAME: &str = "recent-key-usage.json";
/// 全表最大记录条数（超出按 `usedAtMs` 从旧到新淘汰）。
pub const MAX_USAGE_RECORDS: usize = 4096;
/// 单任务最多保留的入口数（超出按 `usedAtMs` 淘汰最旧入口记录）。
pub const MAX_ENTRIES_PER_THREAD: usize = 64;
/// 单个备注名最大字符数（与配置层 Key label 上限一致）。
pub const MAX_LABEL_CHARS: usize = 64;

const MAX_USAGE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const DEBOUNCE_WINDOW: Duration = Duration::from_millis(250);
const FLUSH_TOTAL_BUDGET: Duration = Duration::from_secs(3);
const DROP_TOTAL_BUDGET: Duration = Duration::from_millis(800);
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeyUsageEntry {
    label: String,
    used_at_ms: i64,
}

type UsageTable = BTreeMap<String, BTreeMap<String, KeyUsageEntry>>;

struct StoreState {
    table: UsageTable,
    version: u64,
}

struct StoreShared {
    path: PathBuf,
    state: Mutex<StoreState>,
    write_count: AtomicUsize,
}

enum WorkerCmd {
    Dirty,
    Flush(mpsc::Sender<bool>),
    Stop,
}

const SIGNAL_CHANNEL_CAPACITY: usize = 1;

/// 线程安全的最近 Key 备注名存储。
///
/// 请求路径只做内存小表更新与非阻塞通道通知；单后台 worker 以固定窗口去抖合并写盘，
/// 克隆快照后立即释放表锁，再离线序列化与原子替换文件（写盘期间不持表锁、不阻塞查询）。
#[derive(Debug)]
pub struct RecentKeyUsageStore {
    shared: Arc<StoreShared>,
    tx: mpsc::SyncSender<WorkerCmd>,
    worker: Mutex<Option<WorkerHandle>>,
}

#[derive(Debug)]
struct WorkerHandle {
    join: JoinHandle<()>,
    done_rx: mpsc::Receiver<()>,
}

impl std::fmt::Debug for StoreShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreShared").finish_non_exhaustive()
    }
}

fn canonical_thread_key(raw: &str) -> String {
    let t = raw.trim();
    uuid::Uuid::parse_str(t)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| t.to_string())
}

fn clean_label(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    Some(t.chars().take(MAX_LABEL_CHARS).collect())
}

fn enforce_thread_limit(entries: &mut BTreeMap<String, KeyUsageEntry>) {
    if entries.len() <= MAX_ENTRIES_PER_THREAD {
        return;
    }
    let mut keys: Vec<(i64, String)> = entries
        .iter()
        .map(|(eid, e)| (e.used_at_ms, eid.clone()))
        .collect();
    keys.sort();
    let excess = entries.len() - MAX_ENTRIES_PER_THREAD;
    for (_, eid) in keys.into_iter().take(excess) {
        entries.remove(&eid);
    }
}

fn enforce_global_limit(table: &mut UsageTable) {
    let total: usize = table.values().map(BTreeMap::len).sum();
    if total <= MAX_USAGE_RECORDS {
        return;
    }
    let mut order: Vec<(i64, String, String)> = Vec::with_capacity(total);
    for (tid, entries) in table.iter() {
        for (eid, e) in entries {
            order.push((e.used_at_ms, tid.clone(), eid.clone()));
        }
    }
    order.sort();
    let excess = total - MAX_USAGE_RECORDS;
    for (_, tid, eid) in order.into_iter().take(excess) {
        if let Some(entries) = table.get_mut(&tid) {
            entries.remove(&eid);
        }
    }
    table.retain(|_, entries| !entries.is_empty());
}

fn enforce_limits(table: &mut UsageTable) {
    for entries in table.values_mut() {
        enforce_thread_limit(entries);
    }
    enforce_global_limit(table);
}

impl RecentKeyUsageStore {
    /// 打开指定路径的存储文件；文件不存在、损坏或格式非法时按空表处理，绝不 panic。
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut table: UsageTable = read_bounded_bytes(&path, MAX_USAGE_FILE_BYTES)
            .and_then(|bytes| serde_json::from_slice::<UsageTable>(&bytes).ok())
            .unwrap_or_default();

        for entries in table.values_mut() {
            entries.retain(|eid, e| !eid.trim().is_empty() && clean_label(&e.label).is_some());
            for e in entries.values_mut() {
                if let Some(label) = clean_label(&e.label) {
                    e.label = label;
                }
            }
        }
        table.retain(|tid, entries| !tid.trim().is_empty() && !entries.is_empty());
        enforce_limits(&mut table);

        let shared = Arc::new(StoreShared {
            path,
            state: Mutex::new(StoreState { table, version: 0 }),
            write_count: AtomicUsize::new(0),
        });
        let (tx, rx) = mpsc::sync_channel(SIGNAL_CHANNEL_CAPACITY);
        let worker_shared = shared.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let join = std::thread::spawn(move || {
            worker_loop(worker_shared, rx);
            let _ = done_tx.send(());
        });
        Self {
            shared,
            tx,
            worker: Mutex::new(Some(WorkerHandle { join, done_rx })),
        }
    }

    /// 在 CXS `data_dir` 下按默认文件名打开存储。
    pub fn for_data_dir(data_dir: &Path) -> Self {
        Self::open(data_dir.join(DEFAULT_FILE_NAME))
    }

    /// 记录某任务在某入口实际用于上游响应的 Key 备注名。
    /// 只更新内存表并 `try_send` 非阻塞通知后台 worker（通道满表示已有刷新调度，直接跳过）。
    /// 时间戳新的记录优先：本次 `used_at_ms` 不早于已存时间戳时更新（同毫秒后写覆盖），更早的乱序写入不覆盖；
    /// 持久化失败不影响转发与内存结果。
    pub fn record(&self, thread_id: &str, entry_key: &str, label: &str, used_at_ms: i64) {
        let Some(clean_label) = clean_label(label) else {
            return;
        };
        let tid = canonical_thread_key(thread_id);
        let eid = entry_key.trim();
        if tid.is_empty() || eid.is_empty() {
            return;
        }

        {
            let mut state = self.shared.state.lock().unwrap();
            let entries = state.table.entry(tid).or_default();
            entries
                .entry(eid.to_string())
                .and_modify(|existing| {
                    if used_at_ms >= existing.used_at_ms {
                        existing.label = clean_label.clone();
                        existing.used_at_ms = used_at_ms;
                    }
                })
                .or_insert(KeyUsageEntry {
                    label: clean_label,
                    used_at_ms,
                });
            enforce_thread_limit(entries);
            // 单任务上限恒为 MAX_ENTRIES_PER_THREAD，线程数不超过两者比值即保证总记录数不超限，
            // 常见路径无需遍历全表求和。
            if state.table.len() > MAX_USAGE_RECORDS / MAX_ENTRIES_PER_THREAD {
                enforce_global_limit(&mut state.table);
            }
            state.version = state.version.wrapping_add(1);
        }
        let _ = self.tx.try_send(WorkerCmd::Dirty);
    }

    /// 同步刷新屏障：发送与 ack 共享同一 `FLUSH_TOTAL_BUDGET` 截止时间，绝不无限阻塞。
    /// 返回 `true` 表示刷新已确认落盘（或无脏数据）；超时、通道断开或写盘失败返回 `false`。
    pub fn flush(&self) -> bool {
        self.flush_within(FLUSH_TOTAL_BUDGET)
    }

    fn flush_within(&self, budget: Duration) -> bool {
        let deadline = Instant::now()
            .checked_add(budget)
            .unwrap_or_else(Instant::now);
        let (ack_tx, ack_rx) = mpsc::channel();
        if !send_worker_cmd_until(&self.tx, WorkerCmd::Flush(ack_tx), deadline) {
            return false;
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return false;
        }
        matches!(ack_rx.recv_timeout(remain), Ok(true))
    }

    /// 查询某任务在指定入口最近使用的 Key 备注名。
    pub fn label_for(&self, thread_id: &str, entry_key: &str) -> Option<String> {
        let tid = canonical_thread_key(thread_id);
        self.shared
            .state
            .lock()
            .unwrap()
            .table
            .get(&tid)?
            .get(entry_key.trim())
            .map(|e| e.label.clone())
    }

    /// 查询某任务最近一次使用的 Key 备注名（跨入口取 `usedAtMs` 最大者，同毫秒按 `entryKey` 稳定排序）。
    pub fn label_for_task(&self, thread_id: &str) -> Option<String> {
        let tid = canonical_thread_key(thread_id);
        let state = self.shared.state.lock().unwrap();
        state
            .table
            .get(&tid)?
            .iter()
            .max_by(|(ka, a), (kb, b)| {
                (a.used_at_ms, ka.as_str()).cmp(&(b.used_at_ms, kb.as_str()))
            })
            .map(|(_, e)| e.label.clone())
    }
}

impl Drop for RecentKeyUsageStore {
    fn drop(&mut self) {
        let deadline = Instant::now()
            .checked_add(DROP_TOTAL_BUDGET)
            .unwrap_or_else(Instant::now);
        let _ = send_worker_cmd_until(&self.tx, WorkerCmd::Stop, deadline);
        if let Ok(mut guard) = self.worker.lock() {
            if let Some(w) = guard.take() {
                let remain = deadline.saturating_duration_since(Instant::now());
                if !remain.is_zero() {
                    let _ = w.done_rx.recv_timeout(remain);
                }
                // 收到 done 后线程已退出循环，直接丢弃句柄即可；超时则 detach，绝不无限 join。
                drop(w.join);
            }
        }
    }
}

/// 有界 `try_send` 循环：通道满时短睡重试至 `deadline`，断开立即失败，永不越过截止时间久睡。
fn send_worker_cmd_until(
    tx: &mpsc::SyncSender<WorkerCmd>,
    mut cmd: WorkerCmd,
    deadline: Instant,
) -> bool {
    loop {
        match tx.try_send(cmd) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Full(returned)) => {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                cmd = returned;
                let remain = deadline.saturating_duration_since(now);
                std::thread::sleep(remain.min(Duration::from_millis(5)));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

/// 仅在 worker 线程内调用：表锁内只克隆快照，序列化与原子写盘均在表锁外完成。
/// 返回 `true` 表示当前内存版本已落盘（或无脏数据），`false` 表示本次原子写失败。
fn flush_once(shared: &StoreShared, persisted_version: &mut u64) -> bool {
    let (version, snapshot) = {
        let state = shared.state.lock().unwrap();
        if state.version == *persisted_version {
            return true;
        }
        (state.version, state.table.clone())
    };
    match write_atomic(&shared.path, &snapshot) {
        Ok(()) => {
            *persisted_version = version;
            shared.write_count.fetch_add(1, Ordering::Relaxed);
            true
        }
        Err(err) => {
            log::warn!(
                "最近 Key 备注名持久化失败 kind={:?} os={:?}",
                err.kind(),
                err.raw_os_error()
            );
            false
        }
    }
}

fn write_atomic(path: &Path, table: &UsageTable) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(table).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "usage record serialize failed",
        )
    })?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp-{}-{seq}", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, &bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// 单 worker 事件循环：固定窗口去抖（不因持续写入无限顺延）+ 排空多余通知合并刷新。
fn worker_loop(shared: Arc<StoreShared>, rx: mpsc::Receiver<WorkerCmd>) {
    let mut persisted_version = 0u64;
    let mut due_at: Option<Instant> = None;

    loop {
        let mut do_flush = false;
        let cmd = match due_at {
            None => match rx.recv() {
                Ok(c) => Some(c),
                Err(mpsc::RecvError) => {
                    let _ = flush_once(&shared, &mut persisted_version);
                    return;
                }
            },
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    do_flush = true;
                    None
                } else {
                    match rx.recv_timeout(deadline - now) {
                        Ok(c) => Some(c),
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            do_flush = true;
                            None
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            let _ = flush_once(&shared, &mut persisted_version);
                            return;
                        }
                    }
                }
            }
        };

        if do_flush {
            let _ = flush_once(&shared, &mut persisted_version);
            due_at = None;
            continue;
        }

        let mut stop = false;
        let mut immediate_flush = false;
        let mut acks: Vec<mpsc::Sender<bool>> = Vec::new();
        if let Some(first) = cmd {
            match first {
                WorkerCmd::Dirty => {
                    if due_at.is_none() {
                        due_at = Some(Instant::now() + DEBOUNCE_WINDOW);
                    }
                }
                WorkerCmd::Flush(ack) => {
                    immediate_flush = true;
                    acks.push(ack);
                }
                WorkerCmd::Stop => stop = true,
            }
        }

        while let Ok(extra) = rx.try_recv() {
            match extra {
                WorkerCmd::Dirty => {
                    if due_at.is_none() {
                        due_at = Some(Instant::now() + DEBOUNCE_WINDOW);
                    }
                }
                WorkerCmd::Flush(ack) => {
                    immediate_flush = true;
                    acks.push(ack);
                }
                WorkerCmd::Stop => {
                    stop = true;
                    break;
                }
            }
        }

        let flush_ok = if immediate_flush || stop {
            let ok = flush_once(&shared, &mut persisted_version);
            due_at = None;
            ok
        } else {
            true
        };
        for ack in acks {
            let _ = ack.send(flush_ok);
        }
        if stop {
            return;
        }
    }
}

/// 仅从请求体 `prompt_cache_key` / `conversation_id` 严格解析任务 UUID（规范化小写连字符形式）。
/// 不读取 `previous_response_id`，不哈希正文，非 UUID 或 nil UUID 一律返回 `None`。
pub fn task_uuid_from_body(body: &Value) -> Option<String> {
    for field in ["prompt_cache_key", "conversation_id"] {
        let Some(raw) = body.get(field).and_then(Value::as_str) else {
            continue;
        };
        if let Ok(id) = uuid::Uuid::parse_str(raw.trim()) {
            if !id.is_nil() {
                return Some(id.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TID1: &str = "11111111-1111-4111-8111-111111111111";
    const TID2: &str = "22222222-2222-4222-8222-222222222222";

    #[test]
    fn task_uuid_extraction_is_strict_and_never_guesses() {
        assert_eq!(
            task_uuid_from_body(&json!({"prompt_cache_key": TID1.to_uppercase()})),
            Some(TID1.to_string())
        );
        assert_eq!(
            task_uuid_from_body(&json!({"conversation_id": format!("  {TID1}  ")})),
            Some(TID1.to_string())
        );
        assert_eq!(
            task_uuid_from_body(&json!({
                "prompt_cache_key": "sess-not-uuid",
                "conversation_id": TID2
            })),
            Some(TID2.to_string()),
            "prompt_cache_key 非 UUID 时可回退同请求中合法 UUID 的 conversation_id"
        );
        for body in [
            json!({"prompt_cache_key": "sess-1"}),
            json!({"conversation_id": "conv-42"}),
            json!({"prompt_cache_key": format!("{TID1}-suffix")}),
            json!({"previous_response_id": TID1}),
            json!({"prompt_cache_key": "00000000-0000-0000-0000-000000000000"}),
            json!({"input": "正文包含 UUID 也不解析", "id": TID1}),
        ] {
            assert_eq!(task_uuid_from_body(&body), None, "body={body} 不得归属任务");
        }
    }

    #[test]
    fn latest_label_wins_and_entries_and_tasks_are_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let store = RecentKeyUsageStore::for_data_dir(dir.path());
        assert_eq!(store.label_for_task(TID1), None, "未使用过的任务必须 None");

        store.record(TID1, "kimi", "主 Key", 100);
        store.record(TID1, "kimi", "工作 Key A", 200);
        assert_eq!(store.label_for(TID1, "kimi").as_deref(), Some("工作 Key A"));
        store.record(TID1, "kimi", "过期的乱序标签", 150);
        assert_eq!(
            store.label_for(TID1, "kimi").as_deref(),
            Some("工作 Key A"),
            "更早时间戳的乱序写入不得覆盖较新标签"
        );

        store.record(TID1, "kimi2", "第二入口 Key", 300);
        assert_eq!(
            store.label_for(TID1, "kimi").as_deref(),
            Some("工作 Key A"),
            "不同 entryKey 的记录互不覆盖"
        );
        assert_eq!(
            store.label_for(TID1, "kimi2").as_deref(),
            Some("第二入口 Key")
        );
        assert_eq!(
            store.label_for_task(TID1).as_deref(),
            Some("第二入口 Key"),
            "任务级展示取该任务最近一次的 label"
        );

        store.record(TID2, "kimi", "别的任务 Key", 250);
        assert_eq!(store.label_for_task(TID1).as_deref(), Some("第二入口 Key"));
        assert_eq!(store.label_for_task(TID2).as_deref(), Some("别的任务 Key"));
        assert_eq!(store.label_for(TID2, "kimi2"), None);
    }

    #[test]
    fn persists_across_reopen_tolerates_corruption_and_never_stores_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join(DEFAULT_FILE_NAME);
        const SECRET: &str = "sk-secret-value-that-must-never-be-written";

        {
            let store = RecentKeyUsageStore::for_data_dir(dir.path());
            store.record(TID1, "kimi", "主 Key（默认 Key）", 1_700_000_000_000);
            store.record(&TID1.to_uppercase(), "solo", "默认 Key", 1_700_000_001_000);
        }

        let raw = std::fs::read_to_string(&file_path).unwrap();
        assert!(!raw.contains(SECRET));
        assert!(
            !raw.contains(dir.path().to_str().unwrap()),
            "文件不得写入本机路径"
        );
        assert!(raw.contains("usedAtMs") && !raw.contains("used_at_ms"));

        let reopened = RecentKeyUsageStore::for_data_dir(dir.path());
        assert_eq!(
            reopened.label_for(TID1, "kimi").as_deref(),
            Some("主 Key（默认 Key）")
        );
        assert_eq!(reopened.label_for_task(TID1).as_deref(), Some("默认 Key"));
        assert_eq!(reopened.label_for_task(TID2), None);

        std::fs::write(&file_path, b"{ not valid json").unwrap();
        let corrupt = RecentKeyUsageStore::for_data_dir(dir.path());
        assert_eq!(
            corrupt.label_for_task(TID1),
            None,
            "损坏 JSON 静默按空表处理"
        );
        corrupt.record(TID2, "kimi", "恢复后新记录", 10);
        corrupt.flush();
        let reopened2 = RecentKeyUsageStore::for_data_dir(dir.path());
        assert_eq!(
            reopened2.label_for(TID2, "kimi").as_deref(),
            Some("恢复后新记录")
        );

        std::fs::write(
            &file_path,
            serde_json::to_vec(&json!({
                TID1: { "kimi": { "label": "超".repeat(200), "usedAtMs": 5 } }
            }))
            .unwrap(),
        )
        .unwrap();
        let long_label = RecentKeyUsageStore::for_data_dir(dir.path())
            .label_for(TID1, "kimi")
            .unwrap();
        assert_eq!(long_label.chars().count(), MAX_LABEL_CHARS);
    }

    #[test]
    fn limits_bound_per_thread_and_global_counts_evicting_oldest() {
        let mut table = UsageTable::new();
        let mut heavy = BTreeMap::new();
        for i in 0..(MAX_ENTRIES_PER_THREAD + 10) {
            heavy.insert(
                format!("entry-{i:03}"),
                KeyUsageEntry {
                    label: format!("label-{i}"),
                    used_at_ms: i as i64,
                },
            );
        }
        table.insert(TID1.to_string(), heavy);
        enforce_limits(&mut table);
        let entries = table.get(TID1).unwrap();
        assert_eq!(entries.len(), MAX_ENTRIES_PER_THREAD);
        assert!(entries.values().all(|e| e.used_at_ms >= 10));

        table.clear();
        for t in 0..(MAX_USAGE_RECORDS / 50 + 10) {
            let tid = uuid::Uuid::from_u128(t as u128 + 1).to_string();
            for k in 0..100 {
                table.entry(tid.clone()).or_default().insert(
                    format!("k{k}"),
                    KeyUsageEntry {
                        label: format!("L{t}-{k}"),
                        used_at_ms: (t * 100 + k) as i64,
                    },
                );
            }
        }
        enforce_limits(&mut table);
        let total: usize = table.values().map(BTreeMap::len).sum();
        assert_eq!(total, MAX_USAGE_RECORDS);
        assert!(table.values().flatten().all(|(_, e)| e.used_at_ms >= 0));
        assert!(
            !table.values().flatten().any(|(_, e)| e.label == "L0-0"),
            "最旧记录必须被淘汰"
        );
    }

    #[test]
    fn removed_key_history_remains_and_unused_task_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = RecentKeyUsageStore::for_data_dir(dir.path());
        store.record(TID1, "kimi", "将被删除的 Key 备注", 100);
        // 模拟配置中删除/停用该 Key：存储层不查配置表、不按配置反向清理，保留历史事实。
        drop(store);
        let reopened = RecentKeyUsageStore::for_data_dir(dir.path());
        assert_eq!(
            reopened.label_for_task(TID1).as_deref(),
            Some("将被删除的 Key 备注"),
            "删除/停用 Key 后保留历史 label，且退出 Drop 会 flush 未落盘的内存更新"
        );
        assert_eq!(reopened.label_for_task(TID2), None);
    }

    #[test]
    fn high_frequency_records_coalesce_into_single_write_on_flush() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join(DEFAULT_FILE_NAME);
        let store = RecentKeyUsageStore::for_data_dir(dir.path());
        assert_eq!(store.shared.write_count.load(Ordering::Relaxed), 0);

        for i in 0..200u64 {
            store.record(TID1, "kimi", &format!("label-{i}"), 1_000 + i as i64);
        }
        store.flush();
        assert_eq!(
            store.shared.write_count.load(Ordering::Relaxed),
            1,
            "200 次高频突发 record 合并到一次刷新时必须只写盘一次"
        );

        let raw = std::fs::read_to_string(&file_path).unwrap();
        let disk_table: UsageTable = serde_json::from_str(&raw).unwrap();
        assert_eq!(disk_table[TID1]["kimi"].label, "label-199");
        let reopened = RecentKeyUsageStore::for_data_dir(dir.path());
        assert_eq!(
            reopened.label_for(TID1, "kimi").as_deref(),
            Some("label-199")
        );

        store.flush();
        assert_eq!(
            store.shared.write_count.load(Ordering::Relaxed),
            1,
            "无新变更时重复 flush 不得产生多余写盘"
        );
    }

    #[test]
    fn flush_bounded_returns_true_and_persists_while_background_arc_held() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RecentKeyUsageStore::for_data_dir(dir.path()));
        let (park_tx, park_rx) = mpsc::channel::<()>();
        let bg_store = store.clone();
        let bg = std::thread::spawn(move || {
            let _held = bg_store;
            let _ = park_rx.recv();
        });

        store.record(TID1, "kimi", "后台持 Arc 时的退出标签", 777);
        assert!(store.flush(), "有界 flush 必须确认落盘成功");
        assert!(store.flush(), "无脏数据时重复 flush 应立即成功且幂等");
        assert!(dir.path().join(DEFAULT_FILE_NAME).is_file());
        let other_reader = RecentKeyUsageStore::for_data_dir(dir.path());
        assert_eq!(
            other_reader.label_for(TID1, "kimi").as_deref(),
            Some("后台持 Arc 时的退出标签")
        );

        drop(park_tx);
        bg.join().unwrap();
    }

    #[test]
    fn flush_send_and_ack_deadlines_are_bounded_on_full_or_closed_channel() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = RecentKeyUsageStore::for_data_dir(dir.path());
        let (dead_tx, dead_rx) = mpsc::sync_channel(1);
        drop(dead_rx);
        store.tx = dead_tx;
        let t0 = Instant::now();
        assert!(!store.flush_within(Duration::from_millis(100)));
        assert!(t0.elapsed() < Duration::from_secs(2));

        // 有界通道已满且接收端永不消费：发送重试必须受 budget 截止，不得无限阻塞。
        let (full_tx, full_rx) = mpsc::sync_channel(1);
        full_tx.try_send(WorkerCmd::Dirty).unwrap();
        store.tx = full_tx;
        let t1 = Instant::now();
        assert!(!store.flush_within(Duration::from_millis(80)));
        assert!(
            t1.elapsed() < Duration::from_secs(2),
            "flush 发送必须在有界时间内返回"
        );
        drop(full_rx);
    }

    #[test]
    fn subprocess_arc_held_exit_flush_child_helper() {
        let Ok(dir_str) = std::env::var("CRS_EXIT_FLUSH_CHILD_DIR") else {
            return; // 非子进程模式下静默通过
        };
        let store = Arc::new(RecentKeyUsageStore::for_data_dir(Path::new(&dir_str)));
        // 后台线程持有一个永不释放的 Arc 克隆，确保进程退出时 store 的 Drop 绝不执行。
        let keep_arc = store.clone();
        std::thread::spawn(move || {
            let _never_drop = keep_arc;
            loop {
                std::thread::park();
            }
        });
        store.record(TID1, "kimi", "子进程退出前已 flush", 999);
        assert!(store.flush(), "子进程退出前显式有界 flush 必须成功");
        std::process::exit(0);
    }

    #[test]
    fn subprocess_holding_arc_exits_after_bounded_flush_persists_file() {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(exe)
            .args([
                "--exact",
                "recent_key_usage::tests::subprocess_arc_held_exit_flush_child_helper",
                "--nocapture",
            ])
            .env("CRS_EXIT_FLUSH_CHILD_DIR", dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("子进程 flush 后退出超时（不得卡住超过有界等待）");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "子进程应正常 exit(0): {status}");
        let reopened = RecentKeyUsageStore::for_data_dir(dir.path());
        assert_eq!(
            reopened.label_for(TID1, "kimi").as_deref(),
            Some("子进程退出前已 flush"),
            "后台 Arc 仍持有导致 Drop 未运行时，退出前 flush 也必须保证文件落盘可读"
        );
    }

    #[test]
    fn background_debounce_persists_without_explicit_flush() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join(DEFAULT_FILE_NAME);
        let store = RecentKeyUsageStore::for_data_dir(dir.path());
        store.record(TID1, "kimi", "自动落盘标签", 42);

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut persisted = false;
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&file_path) {
                if text.contains("自动落盘标签") {
                    persisted = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            persisted,
            "后台 worker 应在去抖窗口内自动落盘，无需显式 flush"
        );
    }

    #[test]
    fn concurrent_record_and_query_do_not_deadlock_or_leave_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RecentKeyUsageStore::for_data_dir(dir.path()));
        let (done_tx, done_rx) = mpsc::channel();

        for t in 0..8u128 {
            let s = store.clone();
            let tx = done_tx.clone();
            std::thread::spawn(move || {
                for i in 0..120u64 {
                    let tid = uuid::Uuid::from_u128(t * 1_000 + (i % 30) as u128 + 1).to_string();
                    s.record(&tid, "kimi", &format!("k-{t}-{i}"), i as i64);
                    let _ = s.label_for_task(&tid);
                    if i % 20 == 0 {
                        s.flush();
                    }
                }
                let _ = tx.send(());
            });
        }
        drop(done_tx);
        for _ in 0..8 {
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("并发 record/flush/查询不得死锁");
        }

        store.flush();
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            entries,
            vec![dir.path().join(DEFAULT_FILE_NAME)],
            "原子替换完成后目录内只保留正式文件，不残留 tmp 文件"
        );
        let reopened = RecentKeyUsageStore::for_data_dir(dir.path());
        assert!(reopened
            .label_for_task(&uuid::Uuid::from_u128(1).to_string())
            .is_some());
    }
}
