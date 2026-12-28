//! 迁移预检只读有效回放前缀。只保留计数和工具配对状态，不返回原始历史。

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

const MAX_SHARDS: usize = 128;
const MAX_ENTRIES: usize = 250_000;
const MAX_BYTES: u64 = crate::codex_paths::MAX_SHARD_BYTES;
pub(super) const MAX_LINE: u64 = crate::codex_paths::MAX_LINE_BYTES;
const MAX_TOOLS: usize = 32_768;
const LIMIT: &str = "历史超过只读预检的资源上限";
const INVALID: &str = "历史记录不完整或无法识别";
const LINEAGE: &str = "历史分片引用缺失、重复或成环";
const BOUNDARY: &str = "历史前缀边界无效";
const OWNER: &str = "无法确认历史分片的归属";
const READ_ERROR: &str = "无法读取或解压历史分片";

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayReport {
    pub messages: usize,
    pub reasoning_content: usize,
    pub encrypted_reasoning: usize,
    /// 每个无效调用 ID 算一项，每条没有 ID 的记录算一项。
    pub incomplete_tools: usize,
    pub complete_tool_pairs: usize,
    pub shards: usize,
}

type Check<T> = Result<T, &'static str>;

#[derive(Debug, PartialEq, Eq)]
struct Base {
    reference: String,
    bytes: u64,
    ordinal: Option<u64>,
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn header(record: &Value, owner: &str) -> Check<Option<Base>> {
    if record["type"] != "session_meta" {
        return Err(INVALID);
    }
    let meta = &record["payload"];
    let id = meta
        .get("id")
        .or_else(|| meta.get("session_id"))
        .and_then(Value::as_str);
    // `session_id` 是根会话 ID：子代理和 fork 会继承父会话，不能要求它等于
    // 当前分片自己的 `id`。归属只按分片自身 owner 校验。
    if id != Some(owner) {
        return Err(OWNER);
    }
    let base = &meta["history_base"];
    if base.is_null() {
        return Ok(None);
    }
    let reference = base["thread_id"]
        .as_str()
        .filter(|id| identifier(id))
        .ok_or(LINEAGE)?;
    let bytes = base["end_byte_offset"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or(BOUNDARY)?;
    if bytes > MAX_BYTES {
        return Err(LIMIT);
    }
    let ordinal = base
        .get("end_ordinal_exclusive")
        .map(|v| v.as_u64().ok_or(BOUNDARY))
        .transpose()?;
    Ok(Some(Base {
        reference: reference.to_owned(),
        bytes,
        ordinal,
    }))
}

/// 从 rollout 文件名解析 `(owner_id, ref_id)`。跨线程 fork 的父分片可以拥有
/// 不同的 owner，因此索引必须按分片 ref_id，而不是按当前线程过滤文件名。
fn shard_identity(path: &Path) -> Option<(String, String)> {
    let name = path.file_name()?.to_str()?.strip_prefix("rollout-")?;
    let stem = name
        .strip_suffix(".zst")
        .unwrap_or(name)
        .strip_suffix(".jsonl")?;
    let ids = if stem.as_bytes().get(10) == Some(&b'T') && stem.as_bytes().get(19) == Some(&b'-') {
        stem.get(20..)?
    } else {
        stem
    };
    let (owner, reference) = ids
        .split_once('_')
        .map_or((ids, ids), |(owner, suffix)| (owner, suffix));
    (identifier(owner) && identifier(reference)).then(|| (owner.to_string(), reference.to_string()))
}

#[derive(Clone)]
struct ShardLocation {
    path: PathBuf,
    root: PathBuf,
    owner: String,
    reference: String,
}

fn shard_index(root: &Path) -> Check<HashMap<String, Option<ShardLocation>>> {
    let mut index = HashMap::new();
    let mut dirs = vec![root.to_owned()];
    let mut remaining = MAX_ENTRIES;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).map_err(|_| READ_ERROR)? {
            remaining = remaining.checked_sub(1).ok_or(LIMIT)?;
            let entry = entry.map_err(|_| READ_ERROR)?;
            let kind = entry.file_type().map_err(|_| READ_ERROR)?;
            if kind.is_dir() {
                let path = entry.path();
                // 跳过符号链接及指向其他目录的 Windows 联接点。
                if path.canonicalize().map_err(|_| READ_ERROR)? == path {
                    dirs.push(path);
                }
            } else if kind.is_file() {
                let path = entry.path().canonicalize().map_err(|_| READ_ERROR)?;
                if let Some((owner, reference)) = shard_identity(&path) {
                    index
                        .entry(reference.to_owned())
                        .and_modify(|v| *v = None)
                        .or_insert(Some(ShardLocation {
                            path,
                            root: root.to_path_buf(),
                            owner,
                            reference,
                        }));
                }
            }
        }
    }
    Ok(index)
}

/// 合并不同根目录的分片索引：同一 ref_id 指向不同文件（含一目录有同名冲突）时标为 `None`（歧义），
/// 由后续查找按缺失 fail closed，绝不静默偏好其中一个目录。
fn merge_shard_indexes(
    target: &mut HashMap<String, Option<ShardLocation>>,
    other: HashMap<String, Option<ShardLocation>>,
) {
    for (reference, incoming) in other {
        target
            .entry(reference)
            .and_modify(|existing| {
                let identical = match (existing.as_ref(), incoming.as_ref()) {
                    (Some(a), Some(b)) => a.path == b.path,
                    _ => false,
                };
                if !identical {
                    *existing = None;
                }
            })
            .or_insert(incoming);
    }
}

struct Shard {
    path: PathBuf,
    root: PathBuf,
    owner: String,
    base: Option<Base>,
    stamp: (u64, SystemTime),
}

fn stamp(path: &Path) -> Check<(u64, SystemTime)> {
    let meta = path.metadata().map_err(|_| READ_ERROR)?;
    if !meta.is_file() {
        return Err(OWNER);
    }
    if meta.len() > MAX_BYTES {
        return Err(LIMIT);
    }
    Ok((meta.len(), meta.modified().map_err(|_| READ_ERROR)?))
}

fn open(root: &Path, path: &Path) -> Check<BufReader<Box<dyn Read>>> {
    if !path.starts_with(root) || path.canonicalize().map_err(|_| READ_ERROR)? != path {
        return Err(OWNER);
    }
    if !path.is_file() {
        return Err(OWNER);
    }
    let file = File::open(path).map_err(|_| READ_ERROR)?;
    let reader: Box<dyn Read> = if path.extension().is_some_and(|ext| ext == "zst") {
        let mut decoder = zstd::stream::read::Decoder::new(file).map_err(|_| READ_ERROR)?;
        decoder
            .window_log_max(crate::codex_paths::ZSTD_WINDOW_LOG_MAX)
            .map_err(|_| READ_ERROR)?;
        Box::new(decoder)
    } else {
        Box::new(file)
    };
    Ok(BufReader::new(reader))
}

/// 字节数按原始 JSONL 计算，保留 CRLF、UTF-8 和空白在偏移中的实际长度。
fn next_record(
    reader: &mut impl BufRead,
    budget: &mut u64,
    digest: Option<&mut Sha256>,
) -> Check<Option<(Value, u64, bool)>> {
    let mut line = Vec::new();
    let max = MAX_LINE.min(*budget);
    let n = reader
        .take(max + 1)
        .read_until(b'\n', &mut line)
        .map_err(|_| READ_ERROR)? as u64;
    if n == 0 {
        return Ok(None);
    }
    if n > max {
        return Err(LIMIT);
    }
    *budget -= n;
    let terminated = line.ends_with(b"\n");
    let record = serde_json::from_slice(&line).map_err(|_| INVALID)?;
    if let Some(digest) = digest {
        digest.update(&line);
    }
    Ok(Some((record, n, terminated)))
}

/// 先逆向确认引用，只保留分片描述。回放时正向逐个打开，避免多层解压窗口叠加。
fn chain(root: &Path, owner: &str, active: PathBuf, budget: &mut u64) -> Check<Vec<Shard>> {
    let (active_owner, active_ref) = shard_identity(&active).ok_or(OWNER)?;
    if active_owner != owner {
        return Err(OWNER);
    }
    let mut current = ShardLocation {
        path: active,
        root: root.to_path_buf(),
        owner: active_owner,
        reference: active_ref,
    };
    let mut result = Vec::new();
    let mut visited = HashSet::new();
    let mut index = None;
    loop {
        if result.len() >= MAX_SHARDS {
            return Err(LIMIT);
        }
        let reference = current.reference.clone();
        if !visited.insert(reference.to_owned()) {
            return Err(LINEAGE);
        }
        let mut reader = open(&current.root, &current.path)?;
        let stamp = stamp(&current.path)?;
        let base = header(
            &next_record(&mut reader, budget, None)?.ok_or(INVALID)?.0,
            &current.owner,
        )?;
        result.push(Shard {
            path: current.path.clone(),
            root: current.root.clone(),
            owner: current.owner.clone(),
            base,
            stamp,
        });
        let Some(base) = &result.last().ok_or(LINEAGE)?.base else {
            break;
        };
        if index.is_none() {
            let mut all = shard_index(root)?;
            if let Some(home) = root.parent() {
                let archived = crate::codex_paths::archived_sessions_dir(home);
                if archived.is_dir() {
                    let archived = archived.canonicalize().map_err(|_| READ_ERROR)?;
                    merge_shard_indexes(&mut all, shard_index(&archived)?);
                }
            }
            index = Some(all);
        }
        current = index
            .as_ref()
            .and_then(|map| map.get(&base.reference))
            .and_then(Option::as_ref)
            .ok_or(LINEAGE)?
            .clone();
    }
    Ok(result)
}

enum Tool {
    Pending(&'static str),
    Complete,
    Invalid,
}

#[derive(Default)]
struct Replay {
    report: ReplayReport,
    tools: HashMap<String, Tool>,
}

impl Replay {
    // 一个 ID 只能对应一个先调用、后返回的同类工具对。重复污染整个 ID。
    fn tool(&mut self, item: &Value, family: &'static str, output: bool) -> Check<()> {
        let Some(id) = item["call_id"].as_str().filter(|s| !s.trim().is_empty()) else {
            self.report.incomplete_tools += 1;
            return Ok(());
        };
        if id.len() > 512 || (self.tools.len() >= MAX_TOOLS && !self.tools.contains_key(id)) {
            return Err(LIMIT);
        }
        let state = match (self.tools.get(id), output) {
            (None, false) => Tool::Pending(family),
            (Some(Tool::Pending(kind)), true) if *kind == family => Tool::Complete,
            _ => Tool::Invalid,
        };
        self.tools.insert(id.to_owned(), state);
        Ok(())
    }

    fn item(&mut self, item: &Value) -> Check<()> {
        let kind = item["type"].as_str().ok_or(INVALID)?;
        if let Some((family, output)) = tool_family(kind) {
            return self.tool(item, family, output);
        }
        match kind {
            "message" | "agent_message" => self.report.messages += 1,
            "reasoning" => {
                let content = match &item["content"] {
                    Value::Array(parts) => !parts.is_empty(),
                    Value::String(text) => !text.is_empty(),
                    Value::Null => false,
                    _ => return Err(INVALID),
                };
                self.report.reasoning_content += usize::from(content);
                match &item["encrypted_content"] {
                    Value::String(text) => {
                        self.report.encrypted_reasoning += usize::from(!text.is_empty())
                    }
                    Value::Null => {}
                    _ => return Err(INVALID),
                }
            }
            "web_search_call" | "image_generation_call" | "mcp_call" => {}
            // Codex 本地状态记录，不属于可发送给模型提供商的回放内容。
            "additional_tools" | "configuration_update" => {}
            _ => return Err(INVALID),
        }
        Ok(())
    }

    fn record(&mut self, record: &Value) -> Check<()> {
        let payload = record
            .get("payload")
            .filter(|p| p.is_object())
            .ok_or(INVALID)?;
        match record["type"].as_str().ok_or(INVALID)? {
            "response_item" => {
                if !record["metadata"].is_null() && !record["metadata"].is_object() {
                    return Err(INVALID);
                }
                self.item(payload)?;
            }
            "compacted" => {
                let history = payload["replacement_history"].as_array().ok_or(INVALID)?;
                let metadata = &payload["replacement_history_metadata"];
                if !metadata.is_null()
                    && !metadata.as_array().is_some_and(|entries| {
                        entries.len() == history.len() && entries.iter().all(Value::is_object)
                    })
                {
                    return Err(INVALID);
                }
                *self = Self::default();
                for item in history {
                    self.item(item)?;
                }
            }
            "event_msg" => {
                let kind = payload["type"].as_str().ok_or(INVALID)?;
                if kind == "thread_rolled_back" {
                    return Err(INVALID);
                }
            }
            "turn_context"
            | "world_state"
            | "token_usage_record"
            | "security_risk_score"
            | "dynamic_tools_updated"
            | "inter_agent_communication_metadata" => {}
            _ => return Err(INVALID),
        }
        Ok(())
    }

    fn finish(mut self, shards: usize) -> ReplayReport {
        self.report.shards = shards;
        for tool in self.tools.values() {
            match tool {
                Tool::Complete => self.report.complete_tool_pairs += 1,
                _ => self.report.incomplete_tools += 1,
            }
        }
        self.report
    }
}

fn tool_family(kind: &str) -> Option<(&'static str, bool)> {
    Some(match kind {
        "function_call" => ("function", false),
        "function_call_output" => ("function", true),
        "custom_tool_call" => ("custom", false),
        "custom_tool_call_output" => ("custom", true),
        "computer_call" => ("computer", false),
        "computer_call_output" => ("computer", true),
        "tool_search_call" => ("search", false),
        "tool_search_output" => ("search", true),
        _ => return None,
    })
}

/// 检查指定活动分片及其有效祖先前缀。错误只含固定诊断，不包含路径或内容。
pub fn inspect(
    sessions_root: &Path,
    thread_id: &str,
    active_path: &Path,
) -> Result<ReplayReport, String> {
    let mut replay = Replay::default();
    let shards = walk(sessions_root, thread_id, active_path, None, |record, _| {
        if record["type"] != "session_meta" {
            replay.record(&record)?;
        }
        Ok(())
    })?;
    Ok(replay.finish(shards.shards))
}

/// 检查 `sessions_root` 内是否存在任意子分片通过 `history_base.thread_id` 引用 `active_path`。
/// 用于在改写压缩活动分片前 fail closed，避免破坏潜在父子血缘。
pub(super) fn has_child_referencing(
    sessions_root: &Path,
    owner: &str,
    active_path: &Path,
) -> Result<bool, String> {
    let root = sessions_root.canonicalize().map_err(|_| OWNER)?;
    let active = active_path.canonicalize().map_err(|_| OWNER)?;
    if !active.starts_with(&root) || !active.is_file() {
        return Err(OWNER.into());
    }
    let Some((active_owner, target_ref)) = shard_identity(&active) else {
        return Err(OWNER.into());
    };
    if active_owner != owner {
        return Err(OWNER.into());
    }
    let target_ref = target_ref.to_owned();
    let mut index = shard_index(&root)?;
    if let Some(home) = root.parent() {
        let archived = crate::codex_paths::archived_sessions_dir(home);
        if archived.is_dir() {
            let archived = archived.canonicalize().map_err(|_| READ_ERROR)?;
            merge_shard_indexes(&mut index, shard_index(&archived)?);
        }
    }
    let mut budget = MAX_BYTES;
    for (reference, candidate) in index {
        if reference == target_ref {
            continue;
        }
        let Some(candidate) = candidate else {
            // 同名引用冲突无法排除被子分片引用，保守 fail closed。
            return Err(LINEAGE.into());
        };
        if candidate.path.canonicalize().map_err(|_| READ_ERROR)? == active {
            continue;
        }
        let mut reader = open(&candidate.root, &candidate.path)?;
        let Some((record, _, _)) = next_record(&mut reader, &mut budget, None)? else {
            return Err(INVALID.into());
        };
        if let Some(base) = header(&record, &candidate.owner)? {
            if base.reference == target_ref {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

struct WalkSummary {
    shards: usize,
    active_bytes: u64,
    active_ends_with_newline: bool,
}

fn walk(
    sessions_root: &Path,
    thread_id: &str,
    active_path: &Path,
    mut active_digest: Option<&mut Sha256>,
    mut visit: impl FnMut(Value, bool) -> Check<()>,
) -> Check<WalkSummary> {
    let root = sessions_root.canonicalize().map_err(|_| OWNER)?;
    if !identifier(thread_id) || active_path.components().any(|c| c == Component::ParentDir) {
        return Err(OWNER);
    }
    let active = root.join(active_path).canonicalize().map_err(|_| OWNER)?;
    if !active.starts_with(&root) || !active.is_file() {
        return Err(OWNER);
    }
    let mut budget = MAX_BYTES;
    let shards = chain(&root, thread_id, active, &mut budget)?;
    let writing = active_digest.is_some();
    let mut active_bytes = 0u64;
    let mut active_ends_with_newline = false;
    for (i, shard) in shards.iter().enumerate().rev() {
        let cutoff = i.checked_sub(1).and_then(|n| shards[n].base.as_ref());
        if writing && cutoff.is_some_and(|base| base.ordinal.is_none()) {
            return Err(BOUNDARY);
        }
        let mut reader = open(&shard.root, &shard.path)?;
        let mut offset = 0;
        let mut last_ordinal: Option<u64> = None;
        let mut calibrated = false;
        while cutoff.is_none_or(|base| offset < base.bytes) {
            // 字节偏移完整时不得跨越边界。若偏移落在记录中间，完整 ordinal 可
            // 作为同一血缘元数据里的第二事实源；只有连续序号能证明边界时才校准。
            let limit = cutoff.map_or(u64::MAX, |base| {
                if base.ordinal.is_some() {
                    u64::MAX
                } else {
                    base.bytes - offset
                }
            });
            let Some((record, n, terminated)) = next_record(
                &mut (&mut reader).take(limit),
                &mut budget,
                if i == 0 {
                    active_digest.as_deref_mut()
                } else {
                    None
                },
            )?
            else {
                if cutoff.is_some() || offset == 0 {
                    return Err(BOUNDARY);
                }
                break;
            };
            if i == 0 {
                active_bytes += n;
                active_ends_with_newline = terminated;
            }
            if let Some(base) = cutoff {
                if !terminated && !reader.fill_buf().map_err(|_| READ_ERROR)?.is_empty() {
                    return Err(BOUNDARY);
                }
                let ordinal = record
                    .get("ordinal")
                    .map(|v| v.as_u64().ok_or(BOUNDARY))
                    .transpose()?;
                if let Some(ordinal) = ordinal {
                    if let Some(end) = base.ordinal.filter(|end| ordinal >= *end) {
                        if offset + n == base.bytes {
                            // 字节边界在排除记录末尾，而 ordinal 又要求在记录起点，
                            // 两个事实源直接冲突，不属于记录内部校准。
                            return Err(BOUNDARY);
                        }
                        // 偏移落在第一条不应保留的记录中：只有前一条恰好是 end-1
                        // 才能向后校准到当前记录起点，否则无法证明真实边界。
                        if last_ordinal.and_then(|last| last.checked_add(1)) != Some(end) {
                            return Err(BOUNDARY);
                        }
                        calibrated = true;
                        break;
                    }
                    last_ordinal = Some(ordinal);
                } else if writing || base.ordinal.is_some() {
                    return Err(BOUNDARY);
                }
            }
            if offset == 0 {
                if header(&record, &shard.owner)? != shard.base {
                    return Err(LINEAGE);
                }
                if crate::model_repair::is_guardian_review_payload(&record["payload"]) {
                    return Err("自动审查任务不支持迁移");
                }
            } else if record["type"] == "session_meta" {
                // Fork/子代理种子复制会把父分片的原始 session_meta 一并复制进来。
                // Codex reader 只认首条 session_meta 为当前分片身份，后续仅作历史背景忽略。
                offset += n;
                calibrated |= cutoff.is_some_and(|base| offset > base.bytes);
                continue;
            }
            visit(record, i == 0)?;
            offset += n;
            calibrated |= cutoff.is_some_and(|base| offset > base.bytes);
        }
        if calibrated {
            let (end, last) = cutoff
                .and_then(|base| base.ordinal.zip(last_ordinal))
                .ok_or(BOUNDARY)?;
            // 只允许包含 ordinal=end-1 的完整跨界记录；下一条也必须已经越过边界。
            if last.checked_add(1) != Some(end) {
                return Err(BOUNDARY);
            }
            if let Some((next, _, _)) = next_record(&mut reader, &mut budget, None)? {
                if next["ordinal"].as_u64().is_none_or(|n| n < end) {
                    return Err(BOUNDARY);
                }
            }
        }
        if writing {
            if let Some((end, last)) = cutoff.and_then(|base| base.ordinal.zip(last_ordinal)) {
                // 若 ordinal 有间隙，检查边界后的第一条，避免丢掉仍在范围内的记录。
                if last.checked_add(1) != Some(end) {
                    if let Some((next, _, _)) = next_record(&mut reader, &mut budget, None)? {
                        if next["ordinal"].as_u64().is_none_or(|n| n < end) {
                            return Err(BOUNDARY);
                        }
                    }
                }
            }
        }
    }
    for shard in &shards {
        if shard.path.canonicalize().map_err(|_| READ_ERROR)? != shard.path
            || stamp(&shard.path)? != shard.stamp
        {
            return Err("历史分片在预检期间发生变化");
        }
    }
    Ok(WalkSummary {
        shards: shards.len(),
        active_bytes,
        active_ends_with_newline,
    })
}

pub(super) struct AppendPlan {
    pub settings: Value,
    pub next_ordinal: u64,
    pub checkpoint: Option<Value>,
    pub omitted: usize,
    pub active_sha256: [u8; 32],
    pub active_bytes: u64,
    pub active_ends_with_newline: bool,
}

const RETAINED_CONTEXT_KEYS: [&str; 8] = [
    "assistant_messages",
    "assistant_messages_incomplete",
    "incomplete",
    "next_order",
    "sender_deliveries",
    "user_messages",
    "user_messages_incomplete",
    "verified_answers",
];
const RESUME_METADATA_KEYS: [&str; 5] = [
    "multi_agent_version",
    "last_started_turn_id",
    "turn_attribution",
    "dynamic_tools",
    "previous_turn_settings",
];

fn is_valid_retained_context(value: &Value) -> bool {
    value.as_object().is_some_and(|map| {
        map.keys()
            .all(|k| RETAINED_CONTEXT_KEYS.contains(&k.as_str()))
    })
}

fn is_valid_guardian_history(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_object))
}

fn is_valid_resume_metadata(value: &Value) -> bool {
    value.as_object().is_some_and(|map| {
        map.keys()
            .all(|k| RESUME_METADATA_KEYS.contains(&k.as_str()))
    })
}

/// 单一事实源：判定 `compacted` 检查点 payload 中是否含未知结构或非法类型的复杂字段。
/// 已知结构可在迁移时安全重建；任一校验不通过时一律 fail closed 返回 `true`。
pub(crate) fn is_unsupported_checkpoint_payload(payload: &Value) -> bool {
    let retained = &payload["retained_context"];
    if !retained.is_null() && !is_valid_retained_context(retained) {
        return true;
    }
    let guardian = &payload["guardian_history"];
    if !guardian.is_null() && !is_valid_guardian_history(guardian) {
        return true;
    }
    let resume = &payload["resume_metadata"];
    if !resume.is_null() && !is_valid_resume_metadata(resume) {
        return true;
    }
    false
}

/// 使用独立的工具配对状态清洗 `guardian_history`，不污染主回放 `replay.tools`。
/// 遇到无法识别的条目类型时按安全口径 fail closed 返回错误。
fn sanitize_guardian_history(items: Vec<Value>) -> Result<(Vec<Value>, usize), String> {
    let mut g_replay = Replay::default();
    for item in &items {
        if !item.is_object() {
            return Err(INVALID.to_string());
        }
        g_replay.item(item).map_err(|e| e.to_string())?;
    }
    let mut omitted = 0usize;
    let mut clean = Vec::with_capacity(items.len());
    for item in items {
        let kind = item["type"].as_str().unwrap_or_default();
        let keep = !matches!(
            kind,
            "reasoning" | "additional_tools" | "configuration_update"
        ) && (tool_family(kind).is_none()
            || item["call_id"]
                .as_str()
                .is_some_and(|id| matches!(g_replay.tools.get(id), Some(Tool::Complete))));
        if keep {
            clean.push(item);
        } else {
            omitted += 1;
        }
    }
    Ok((clean, omitted))
}

/// 规划一次有效回放。配对和保留决定都基于最后一个已识别的 compaction。
pub(super) fn plan_append(root: &Path, id: &str, path: &Path) -> Result<AppendPlan, String> {
    use serde_json::json;

    const UNKNOWN_SETTINGS: &str = "活动分片缺少受支持的权威设置";
    let mut replay = Replay::default();
    let mut entries = Vec::new();
    let mut settings = None;
    let mut max_ordinal: Option<u64> = None;
    let mut unsupported_checkpoint_fields = Vec::new();
    let mut compatible_metadata = serde_json::Map::new();
    let mut retained_context: Option<Value> = None;
    let mut guardian_history: Option<Vec<Value>> = None;
    let mut resume_metadata: Option<serde_json::Map<String, Value>> = None;
    let mut token_usage = None;
    let mut digest = Sha256::new();

    let summary = walk(root, id, path, Some(&mut digest), |mut record, active| {
        let kind = record["type"].as_str().ok_or(INVALID)?;
        if active {
            // Codex 的 response_item 与 event_msg 由异步通道落盘，ordinal 可能
            // 交错；物理行序与 history_base 才是回放边界，不能要求全局单调。
            let current = record["ordinal"].as_u64().ok_or(BOUNDARY)?;
            max_ordinal = Some(max_ordinal.map_or(current, |last| last.max(current)));
        }
        if kind == "session_meta" {
            return Ok(());
        }
        replay.record(&record)?;
        match kind {
            "response_item" => {
                let metadata = record["metadata"].take();
                entries.push((record["payload"].take(), metadata));
            }
            "compacted" => {
                let payload = &mut record["payload"];
                let items = payload["replacement_history"].take();
                let Value::Array(items) = items else {
                    return Err(INVALID);
                };
                let metadata = payload["replacement_history_metadata"].take();
                entries.clear();
                match metadata {
                    Value::Null => {
                        entries.extend(items.into_iter().map(|item| (item, Value::Null)))
                    }
                    Value::Array(metadata) => entries.extend(items.into_iter().zip(metadata)),
                    _ => return Err(INVALID),
                }
                unsupported_checkpoint_fields.clear();
                retained_context = None;
                guardian_history = None;
                resume_metadata = None;
                if !payload["retained_context"].is_null() {
                    if is_valid_retained_context(&payload["retained_context"]) {
                        retained_context = Some(payload["retained_context"].take());
                    } else {
                        unsupported_checkpoint_fields.push("retained_context");
                    }
                }
                if !payload["guardian_history"].is_null() {
                    if is_valid_guardian_history(&payload["guardian_history"]) {
                        if let Value::Array(items) = payload["guardian_history"].take() {
                            guardian_history = Some(items);
                        }
                    } else {
                        unsupported_checkpoint_fields.push("guardian_history");
                    }
                }
                compatible_metadata.clear();
                for key in [
                    "mcp_resource_origins",
                    "first_window_id",
                    "previous_window_id",
                    "window_id",
                ] {
                    let value = payload[key].take();
                    if key == "window_id" && value.is_u64() {
                        // 历史整数 ID 表示窗口编号。新检查点保留完整扫描语义。
                        continue;
                    }
                    if !value.is_null() {
                        let valid_window_id = key != "mcp_resource_origins"
                            && value.as_str().is_some_and(|id| !id.trim().is_empty());
                        if !value.is_object() && !valid_window_id {
                            return Err(match key {
                                "first_window_id" => "压缩记录的 first_window_id 格式不受支持",
                                "previous_window_id" => {
                                    "压缩记录的 previous_window_id 格式不受支持"
                                }
                                "window_id" => "压缩记录的 window_id 格式不受支持",
                                _ => "压缩记录的 mcp_resource_origins 格式不受支持",
                            });
                        }
                        compatible_metadata.insert(key.to_owned(), value);
                    }
                }
                if !payload["resume_metadata"].is_null() {
                    if is_valid_resume_metadata(&payload["resume_metadata"]) {
                        if let Value::Object(map) = payload["resume_metadata"].take() {
                            resume_metadata = Some(map);
                        }
                    } else {
                        unsupported_checkpoint_fields.push("resume_metadata");
                    }
                }
                if !payload["latest_token_usage_record"].is_null() {
                    token_usage = Some(payload["latest_token_usage_record"].take());
                }
            }
            "token_usage_record" => token_usage = Some(record["payload"].take()),
            "dynamic_tools_updated" => {
                if let Some(rm) = resume_metadata.as_mut() {
                    let payload = &mut record["payload"];
                    let thread_matches =
                        payload["thread_id"].is_null() || payload["thread_id"] == id;
                    if thread_matches && payload["tools"].is_array() {
                        rm.insert("dynamic_tools".to_owned(), payload["tools"].take());
                    }
                }
            }
            "event_msg" => {
                let event_type = record["payload"]["type"].as_str().unwrap_or_default();
                if event_type == "task_started" {
                    if let Some(rm) = resume_metadata.as_mut() {
                        let payload = &mut record["payload"];
                        if let Some(turn_id) = payload["turn_id"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            rm.insert(
                                "last_started_turn_id".to_owned(),
                                Value::String(turn_id.to_owned()),
                            );
                        }
                        if payload["turn_attribution"].is_object() {
                            rm.insert(
                                "turn_attribution".to_owned(),
                                payload["turn_attribution"].take(),
                            );
                        }
                    }
                } else if active && event_type == "thread_settings_applied" {
                    let timestamp = record
                        .get("timestamp")
                        .and_then(Value::as_str)
                        .filter(|s| !s.contains('['))
                        .and_then(|s| s.parse::<jiff::Timestamp>().ok());
                    let payload = &mut record["payload"];
                    if timestamp.is_none()
                        || (!payload["thread_id"].is_null() && payload["thread_id"] != id)
                        || !payload["thread_settings"].is_object()
                    {
                        // 旧格式或损坏的快照可被后续有效权威设置取代；若它是最新快照，
                        // settings 保持为空，函数末尾仍会 fail closed。
                        settings = None;
                    } else {
                        settings = Some(payload["thread_settings"].take());
                    }
                }
            }
            _ => {}
        }
        Ok(())
    })?;

    if !unsupported_checkpoint_fields.is_empty() {
        return Err(format!(
            "检查点含有未知结构或不受支持的字段：{}",
            unsupported_checkpoint_fields.join("、")
        ));
    }

    let next_ordinal = max_ordinal.and_then(|n| n.checked_add(1)).ok_or(BOUNDARY)?;
    let mut omitted = 0;
    entries.retain(|(item, _)| {
        let kind = item["type"].as_str().unwrap_or_default();
        let keep = !matches!(
            kind,
            "reasoning" | "additional_tools" | "configuration_update"
        ) && (tool_family(kind).is_none()
            || item["call_id"]
                .as_str()
                .is_some_and(|id| matches!(replay.tools.get(id), Some(Tool::Complete))));
        omitted += usize::from(!keep);
        keep
    });
    let (clean_guardian, guardian_omitted) = match guardian_history {
        Some(items) => {
            let (clean, count) = sanitize_guardian_history(items)?;
            (Some(clean), count)
        }
        None => (None, 0),
    };
    let total_omitted = omitted + guardian_omitted;
    let checkpoint = if omitted == 0 && guardian_omitted == 0 {
        None
    } else {
        let (items, metadata): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
        let mut payload = Value::Object(compatible_metadata);
        payload["message"] = json!("");
        payload["replacement_history"] = Value::Array(items);
        if metadata.iter().any(|value| !value.is_null()) {
            payload["replacement_history_metadata"] = Value::Array(
                metadata
                    .into_iter()
                    .map(|value| if value.is_null() { json!({}) } else { value })
                    .collect(),
            );
        }
        if let Some(rc) = retained_context {
            payload["retained_context"] = rc;
        }
        if let Some(gh) = clean_guardian {
            payload["guardian_history"] = Value::Array(gh);
        }
        if let Some(rm) = resume_metadata {
            payload["resume_metadata"] = Value::Object(rm);
        }
        if let Some(record) = token_usage {
            payload["latest_token_usage_record"] = record;
        }
        Some(payload)
    };
    Ok(AppendPlan {
        settings: settings.ok_or(UNKNOWN_SETTINGS)?,
        next_ordinal,
        checkpoint,
        omitted: total_omitted,
        active_sha256: digest.finalize().into(),
        active_bytes: summary.active_bytes,
        active_ends_with_newline: summary.active_ends_with_newline,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OWNER_ID: &str = "sample-thread";

    fn meta(owner: &str, base: Option<(&str, usize, u64)>) -> Value {
        let mut record = json!({"type":"session_meta","ordinal":0,"payload":{"id":owner}});
        if let Some((reference, bytes, ordinal)) = base {
            record["payload"]["history_base"] = json!({
                "thread_id":reference, "end_byte_offset":bytes, "end_ordinal_exclusive":ordinal
            });
        }
        record
    }

    fn item(ordinal: u64, payload: Value) -> Value {
        json!({"type":"response_item","ordinal":ordinal,"payload":payload})
    }

    fn lines(records: &[Value]) -> Vec<u8> {
        records
            .iter()
            .map(|record| format!("{record}\r\n"))
            .collect::<String>()
            .into_bytes()
    }

    fn write(root: &Path, id: &str, bytes: &[u8]) -> PathBuf {
        let path = root.join(format!("rollout-{id}.jsonl"));
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn replays_only_the_raw_prefixes_across_plain_and_compressed_shards() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let subdir = root.join("shards");
        fs::create_dir(&subdir).unwrap();
        let mut parent = lines(&[
            meta(OWNER_ID, None),
            item(1, json!({"type":"message","content":[{"text":"合成正文"}]})),
            item(2, json!({"type":"function_call","call_id":"paired"})),
        ]);
        let parent_prefix = parent.len();
        // 父分片被截断的尾部不属于有效上下文。
        parent.extend_from_slice(b"{invalid excluded tail}\n");
        let compressed = zstd::stream::encode_all(&parent[..], 1).unwrap();
        let parent_path = subdir.join(format!("rollout-{OWNER_ID}.jsonl.zst"));
        fs::write(&parent_path, &compressed).unwrap();

        let child_bytes = lines(&[
            meta(OWNER_ID, Some((OWNER_ID, parent_prefix, 3))),
            item(3, json!({"type":"function_call_output","call_id":"paired"})),
            item(
                4,
                json!({"type":"reasoning","content":[{"text":"合成推理"}],"encrypted_content":"opaque"}),
            ),
        ]);
        let child = write(&subdir, "sample-thread_child", &child_bytes);
        let active = write(
            root,
            "sample-thread_active",
            &lines(&[
                meta(OWNER_ID, Some(("child", child_bytes.len(), 5))),
                item(5, json!({"type":"message","content":[]})),
                item(
                    6,
                    json!({"type":"reasoning","content":[],"encrypted_content":""}),
                ),
            ]),
        );

        let report = inspect(root, OWNER_ID, &active).unwrap();
        assert_eq!(
            serde_json::to_value(report).unwrap(),
            json!({
                "messages":2, "reasoningContent":1, "encryptedReasoning":1,
                "incompleteTools":0, "completeToolPairs":1, "shards":3
            })
        );
        assert_eq!(fs::read(parent_path).unwrap(), compressed);
        assert_eq!(fs::read(child).unwrap(), child_bytes);
    }

    #[test]
    fn compaction_replaces_prior_messages_reasoning_and_tool_state() {
        let dir = tempfile::tempdir().unwrap();
        let records = [
            meta(OWNER_ID, None),
            item(1, json!({"type":"message"})),
            item(
                2,
                json!({"type":"reasoning","content":["old"],"encrypted_content":"old"}),
            ),
            item(3, json!({"type":"function_call","call_id":"old"})),
            json!({"type":"compacted","payload":{"replacement_history":[
                {"type":"message"},
                {"type":"custom_tool_call","call_id":"paired"}
            ]}}),
            item(
                5,
                json!({"type":"custom_tool_call_output","call_id":"paired"}),
            ),
            item(6, json!({"type":"agent_message"})),
        ];
        let active = write(dir.path(), OWNER_ID, &lines(&records));
        let report = inspect(dir.path(), OWNER_ID, &active).unwrap();
        assert_eq!(report.messages, 2);
        assert_eq!(report.reasoning_content, 0);
        assert_eq!(report.encrypted_reasoning, 0);
        assert_eq!(report.complete_tool_pairs, 1);
        assert_eq!(report.incomplete_tools, 0);
    }

    #[test]
    fn tool_ids_require_a_single_ordered_match_in_the_same_family() {
        let dir = tempfile::tempdir().unwrap();
        let mut records = vec![meta(OWNER_ID, None)];
        for (kind, id) in [
            ("function_call", Some("valid")),
            ("function_call", Some("duplicate")),
            ("function_call_output", Some("valid")),
            ("function_call_output", Some("duplicate")),
            ("function_call_output", Some("duplicate")),
            ("function_call_output", Some("backwards")),
            ("function_call", Some("backwards")),
            ("custom_tool_call", Some("different")),
            ("function_call_output", Some("different")),
            ("function_call", Some("pending")),
            ("function_call_output", Some("orphan")),
            ("function_call_output", None),
            ("custom_tool_call", Some(" ")),
        ] {
            records.push(item(
                records.len() as u64,
                json!({"type":kind,"call_id":id}),
            ));
        }
        let active = write(dir.path(), OWNER_ID, &lines(&records));
        let report = inspect(dir.path(), OWNER_ID, &active).unwrap();
        assert_eq!(report.complete_tool_pairs, 1);
        assert_eq!(report.incomplete_tools, 7);
    }

    #[test]
    fn rejects_cutoffs_inside_records_past_eof_or_inconsistent_with_ordinal() {
        let dir = tempfile::tempdir().unwrap();
        let parent = lines(&[meta(OWNER_ID, None), item(1, json!({"type":"message"}))]);
        write(dir.path(), OWNER_ID, &parent);
        for (cutoff, ordinal) in [(parent.len() + 1, 2), (parent.len(), 1)] {
            let active = write(
                dir.path(),
                "sample-thread_child",
                &lines(&[meta(OWNER_ID, Some((OWNER_ID, cutoff, ordinal)))]),
            );
            assert_eq!(
                inspect(dir.path(), OWNER_ID, &active).unwrap_err(),
                BOUNDARY
            );
        }
    }

    #[test]
    fn rejects_missing_ambiguous_cyclic_and_foreign_references() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let subdir = root.join("other");
        fs::create_dir(&subdir).unwrap();
        let parent = lines(&[meta(OWNER_ID, None)]);
        let active = write(
            root,
            "sample-thread_child",
            &lines(&[meta(OWNER_ID, Some((OWNER_ID, parent.len(), 1)))]),
        );
        assert_eq!(inspect(root, OWNER_ID, &active).unwrap_err(), LINEAGE);
        write(root, OWNER_ID, &parent);
        write(&subdir, OWNER_ID, &parent);
        assert_eq!(inspect(root, OWNER_ID, &active).unwrap_err(), LINEAGE);

        let foreign = write(
            root,
            "sample-thread_foreign",
            &lines(&[meta("other-thread", None)]),
        );
        let link = |reference| {
            write(
                root,
                "sample-thread_child",
                &lines(&[meta(OWNER_ID, Some((reference, parent.len(), 1)))]),
            )
        };
        assert_eq!(
            inspect(root, OWNER_ID, &link("child")).unwrap_err(),
            LINEAGE
        );
        assert_eq!(
            inspect(root, OWNER_ID, &link("foreign")).unwrap_err(),
            OWNER
        );
        assert_eq!(inspect(root, OWNER_ID, &foreign).unwrap_err(), OWNER);
        assert_eq!(inspect(&subdir, OWNER_ID, &active).unwrap_err(), OWNER);
        assert_eq!(
            inspect(root, OWNER_ID, Path::new("../rollout-sample-thread.jsonl")).unwrap_err(),
            OWNER
        );
    }

    #[test]
    fn invalid_history_returns_generic_errors() {
        let dir = tempfile::tempdir().unwrap();
        let private = "simulated-private-payload";
        for bad in [
            json!({"type":"compacted","payload":{"message":private}}),
            json!({"type":"compacted","payload":{
                "replacement_history":[{"type":"message"}], "replacement_history_metadata":[]
            }}),
            json!({"type":"event_msg","payload":{"type":"thread_rolled_back"}}),
            item(1, json!({"type":private})),
        ] {
            let active = write(dir.path(), OWNER_ID, &lines(&[meta(OWNER_ID, None), bad]));
            assert_eq!(inspect(dir.path(), OWNER_ID, &active).unwrap_err(), INVALID);
        }
        let broken_zstd = dir.path().join("rollout-sample-thread.jsonl.zst");
        fs::write(&broken_zstd, b"not a zstandard frame").unwrap();
        assert_eq!(
            inspect(dir.path(), OWNER_ID, &broken_zstd).unwrap_err(),
            READ_ERROR
        );
    }

    #[test]
    fn decoded_input_obeys_the_byte_budget() {
        let bytes = lines(&[meta(OWNER_ID, None)]);
        let compressed = zstd::stream::encode_all(&bytes[..], 1).unwrap();
        let decoder = zstd::stream::read::Decoder::new(&compressed[..]).unwrap();
        let mut reader = BufReader::new(decoder);
        let mut budget = (bytes.len() - 1) as u64;
        assert_eq!(
            next_record(&mut reader, &mut budget, None).unwrap_err(),
            LIMIT
        );
    }

    #[test]
    fn codex_internal_records_and_superseded_settings_are_supported() {
        let dir = tempfile::tempdir().unwrap();
        let active = write(
            dir.path(),
            OWNER_ID,
            &lines(&[
                meta(OWNER_ID, None),
                item(1, json!({"type":"message","content":[{"text":"合成正文"}]})),
                item(2, json!({"type":"additional_tools","tools":[]})),
                item(3, json!({"type":"configuration_update","settings":{}})),
                item(
                    4,
                    json!({"type":"reasoning","content":["合成推理"],"encrypted_content":""}),
                ),
                json!({"type":"inter_agent_communication_metadata","ordinal":5,"payload":{}}),
                json!({"type":"event_msg","ordinal":6,
                    "timestamp":"2025-01-01T08:00:00+08:00[Asia/Shanghai]",
                    "payload":{"type":"thread_settings_applied","thread_id":OWNER_ID,
                        "thread_settings":{"model":"superseded"}}}),
                json!({"type":"event_msg","ordinal":7,"timestamp":"2025-01-01T00:00:00Z",
                    "payload":{"type":"thread_settings_applied","thread_id":OWNER_ID,
                        "thread_settings":{"model":"current"}}}),
            ]),
        );

        let report = inspect(dir.path(), OWNER_ID, &active).unwrap();
        assert_eq!(report.messages, 1);
        assert_eq!(report.reasoning_content, 1);
        assert_eq!(report.shards, 1);

        let plan = plan_append(dir.path(), OWNER_ID, &active).unwrap();
        assert_eq!(plan.next_ordinal, 8);
        assert_eq!(plan.omitted, 3);
        assert_eq!(plan.settings["model"], "current");
        let checkpoint = plan.checkpoint.unwrap();
        let history = checkpoint["replacement_history"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["type"], "message");
    }

    #[test]
    fn unsupported_latest_authority_settings_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let active = write(
            dir.path(),
            OWNER_ID,
            &lines(&[
                meta(OWNER_ID, None),
                item(1, json!({"type":"message"})),
                json!({"type":"event_msg","ordinal":2,
                    "timestamp":"2025-01-01T08:00:00+08:00[Asia/Shanghai]",
                    "payload":{"type":"thread_settings_applied","thread_id":OWNER_ID,
                        "thread_settings":{"model":"unknown"}}}),
            ]),
        );
        match plan_append(dir.path(), OWNER_ID, &active) {
            Err(error) => assert_eq!(error, "活动分片缺少受支持的权威设置"),
            Ok(_) => panic!("最新设置不受支持时必须中止迁移"),
        }
    }

    #[test]
    fn complete_ordinals_repair_a_cutoff_inside_a_record() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let parent_records = lines(&[
            meta(OWNER_ID, None),
            item(1, json!({"type":"message","content":[{"text":"合成正文"}]})),
            json!({"type":"event_msg","ordinal":2,"payload":{"type":"task_started"}}),
        ]);
        let parent_prefix = lines(&[
            meta(OWNER_ID, None),
            item(1, json!({"type":"message","content":[{"text":"合成正文"}]})),
        ])
        .len();
        for cutoff_inside_record in [parent_prefix + 108, parent_records.len() - 108] {
            write(root, OWNER_ID, &parent_records);
            let active = write(
                root,
                "sample-thread_child",
                &lines(&[
                    meta(OWNER_ID, Some((OWNER_ID, cutoff_inside_record, 2))),
                    json!({"type":"event_msg","ordinal":2,"timestamp":"2025-01-01T00:00:00Z",
                        "payload":{"type":"thread_settings_applied","thread_id":OWNER_ID,
                            "thread_settings":{"model":"current"}}}),
                ]),
            );

            let report = inspect(root, OWNER_ID, &active).unwrap();
            assert_eq!(report.messages, 1);
            assert_eq!(report.shards, 2);
            let plan = plan_append(root, OWNER_ID, &active).unwrap();
            assert_eq!(plan.next_ordinal, 3);
            assert_eq!(plan.settings["model"], "current");
        }
    }

    #[test]
    fn tool_call_and_output_may_share_an_ordinal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let parent_prefix = lines(&[
            meta(OWNER_ID, None),
            item(1, json!({"type":"function_call","call_id":"pair"})),
            item(1, json!({"type":"function_call_output","call_id":"pair"})),
        ]);
        let mut parent_records = parent_prefix.clone();
        parent_records.extend_from_slice(&lines(&[
            json!({"type":"event_msg","ordinal":2,"payload":{"type":"task_started"}}),
        ]));
        write(root, OWNER_ID, &parent_records);
        let active = write(
            root,
            "sample-thread_child",
            &lines(&[
                meta(OWNER_ID, Some((OWNER_ID, parent_prefix.len(), 2))),
                json!({"type":"event_msg","ordinal":2,"timestamp":"2025-01-01T00:00:00Z",
                    "payload":{"type":"thread_settings_applied","thread_id":OWNER_ID,
                        "thread_settings":{"model":"current"}}}),
                item(3, json!({"type":"function_call","call_id":"active-pair"})),
                item(
                    3,
                    json!({"type":"function_call_output","call_id":"active-pair"}),
                ),
            ]),
        );

        let report = inspect(root, OWNER_ID, &active).unwrap();
        assert_eq!(report.complete_tool_pairs, 2);
        let plan = plan_append(root, OWNER_ID, &active).unwrap();
        assert_eq!(plan.next_ordinal, 4);
        assert_eq!(plan.settings["model"], "current");
    }

    #[test]
    fn migration_reads_compressed_ancestor_and_preserves_checkpoint_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let parent = root.join("rollout-sample-thread.jsonl.zst");
        let parent_records = lines(&[
            meta(OWNER_ID, None),
            json!({
                "type": "compacted", "ordinal": 1,
                "payload": {"message":"","window_number":2,"window_id":{"salt":"sample","ordinal":2,"value":10},
                    "first_window_id":"sample-first","previous_window_id":"sample-previous",
                    "replacement_history":[
                        {"type":"message","role":"developer","content":[]},
                        {"type":"function_call","call_id":"pair","name":"sample","arguments":"{}"},
                        {"type":"reasoning","summary":[],"encrypted_content":"opaque"}
                    ],
                    "replacement_history_metadata":[{},{"retain_in_children":true},{}]
                }
            }),
        ]);
        fs::write(
            &parent,
            zstd::stream::encode_all(&parent_records[..], 1).unwrap(),
        )
        .unwrap();
        let mut output = item(
            4,
            json!({"type":"function_call_output","call_id":"pair","output":"sample"}),
        );
        output["metadata"] = json!({"retain_across_windows":true});
        let active = write(
            root,
            "sample-thread_child",
            &lines(&[
                meta(OWNER_ID, Some((OWNER_ID, parent_records.len(), 2))),
                output,
                json!({"type":"event_msg","ordinal":5,"timestamp":"2025-01-01T00:00:00Z",
                "payload":{"type":"thread_settings_applied","thread_id":OWNER_ID,"thread_settings":{}}}),
            ]),
        );
        let plan = plan_append(root, OWNER_ID, &active).unwrap();
        assert_eq!(plan.next_ordinal, 6);
        assert_eq!(plan.omitted, 1);
        let checkpoint = plan.checkpoint.unwrap();
        assert_eq!(
            checkpoint["replacement_history"].as_array().unwrap().len(),
            3
        );
        assert_eq!(
            checkpoint["replacement_history_metadata"][1]["retain_in_children"],
            true
        );
        assert_eq!(
            checkpoint["replacement_history_metadata"][2]["retain_across_windows"],
            true
        );
        assert_eq!(checkpoint["window_id"]["ordinal"], 2);
        assert_eq!(checkpoint["first_window_id"], "sample-first");
        assert_eq!(checkpoint["previous_window_id"], "sample-previous");
        assert!(checkpoint.get("window_number").is_none());
    }

    #[test]
    fn line_limit_allows_17_mib_checkpoint_and_rejects_over_64_mib() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // >16 MiB 且 <=64 MiB 的合成检查点应能正常通过预检与规划。
        let payload_17_mib = "a".repeat(17 * 1024 * 1024);
        let active_ok = write(
            root,
            OWNER_ID,
            &lines(&[
                meta(OWNER_ID, None),
                json!({
                    "type": "compacted",
                    "ordinal": 1,
                    "payload": {
                        "message": "",
                        "replacement_history": [
                            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": payload_17_mib}]}
                        ]
                    }
                }),
                json!({
                    "type": "event_msg",
                    "ordinal": 2,
                    "timestamp": "2025-01-01T00:00:00Z",
                    "payload": {
                        "type": "thread_settings_applied",
                        "thread_id": OWNER_ID,
                        "thread_settings": {"model": "current"}
                    }
                }),
            ]),
        );
        let report = inspect(root, OWNER_ID, &active_ok).unwrap();
        assert_eq!(report.messages, 1);
        let plan = plan_append(root, OWNER_ID, &active_ok).unwrap();
        assert_eq!(plan.next_ordinal, 3);

        // >64 MiB 的单条记录必须仍被上限拒绝。
        let mut budget = MAX_BYTES;
        let mut over = Vec::with_capacity((MAX_LINE as usize) + 16);
        over.extend_from_slice(br#"{"type":"compacted","payload":{"message":""#);
        over.resize((MAX_LINE as usize) + 1, b'x');
        over.extend_from_slice(br#""}}"#);
        over.push(b'\n');
        let err = next_record(&mut BufReader::new(&over[..]), &mut budget, None).unwrap_err();
        assert_eq!(err, LIMIT);
    }

    #[test]
    fn plan_b_rebuilds_known_checkpoint_fields_with_isolated_guardian_sanitization() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let retained = json!({
            "assistant_messages": ["a1"],
            "assistant_messages_incomplete": false,
            "incomplete": false,
            "next_order": 5,
            "sender_deliveries": [],
            "user_messages": ["u1"],
            "user_messages_incomplete": false,
            "verified_answers": []
        });
        let active = write(
            root,
            OWNER_ID,
            &lines(&[
                meta(OWNER_ID, None),
                json!({
                    "type": "compacted",
                    "ordinal": 1,
                    "payload": {
                        "message": "",
                        "window_id": {"salt": "s", "ordinal": 1, "value": 9},
                        "first_window_id": "w-first",
                        "previous_window_id": "w-prev",
                        "mcp_resource_origins": {"srv": "https://example.invalid"},
                        "replacement_history": [
                            {"type": "message", "role": "user", "content": []},
                            {"type": "reasoning", "encrypted_content": "opaque"},
                            {"type": "function_call", "call_id": "shared-id", "name": "f", "arguments": "{}"},
                            {"type": "function_call_output", "call_id": "shared-id", "output": "ok"}
                        ],
                        "retained_context": retained,
                        "guardian_history": [
                            {"type": "message", "role": "user", "content": []},
                            {"type": "reasoning", "encrypted_content": "guardian-opaque"},
                            {"type": "additional_tools", "tools": []},
                            {"type": "function_call", "call_id": "shared-id", "name": "g", "arguments": "{}"},
                            {"type": "function_call_output", "call_id": "shared-id", "output": "g-ok"},
                            {"type": "function_call", "call_id": "orphan-g", "name": "g", "arguments": "{}"}
                        ],
                        "resume_metadata": {
                            "multi_agent_version": 2,
                            "last_started_turn_id": "old-turn",
                            "turn_attribution": {"origin": "old"},
                            "dynamic_tools": [{"name": "old-tool"}],
                            "previous_turn_settings": {"model": "old-model", "approval_policy": "never"}
                        }
                    }
                }),
                json!({
                    "type": "event_msg",
                    "ordinal": 2,
                    "payload": {
                        "type": "task_started",
                        "turn_id": "new-turn",
                        "turn_attribution": {"origin": "new"}
                    }
                }),
                json!({
                    "type": "dynamic_tools_updated",
                    "ordinal": 3,
                    "payload": {
                        "thread_id": OWNER_ID,
                        "tools": [{"name": "new-tool"}]
                    }
                }),
                json!({
                    "type": "event_msg",
                    "ordinal": 4,
                    "timestamp": "2025-01-01T00:00:00Z",
                    "payload": {
                        "type": "thread_settings_applied",
                        "thread_id": OWNER_ID,
                        "thread_settings": {"model": "current"}
                    }
                }),
            ]),
        );

        let plan = plan_append(root, OWNER_ID, &active).unwrap();
        // 主回放剔除 1 条 reasoning，guardian_history 剔除 reasoning + additional_tools + orphan-g = 3 条。
        assert_eq!(plan.omitted, 4);
        let cp = plan.checkpoint.unwrap();
        assert_eq!(cp["retained_context"], retained);
        // 主回放保留 message + 完整 shared-id 工具对。
        assert_eq!(cp["replacement_history"].as_array().unwrap().len(), 3);
        // guardian_history 独立配对未污染主回放，且仅留 message + 完整工具对。
        let gh = cp["guardian_history"].as_array().unwrap();
        assert_eq!(gh.len(), 3);
        assert!(gh
            .iter()
            .all(|i| i["type"] != "reasoning" && i["type"] != "additional_tools"));
        assert!(gh.iter().all(|i| i["call_id"] != "orphan-g"));
        // resume_metadata 已按后续记录刷新。
        assert_eq!(cp["resume_metadata"]["last_started_turn_id"], "new-turn");
        assert_eq!(cp["resume_metadata"]["turn_attribution"]["origin"], "new");
        assert_eq!(
            cp["resume_metadata"]["dynamic_tools"],
            json!([{"name": "new-tool"}])
        );
        assert_eq!(
            cp["resume_metadata"]["previous_turn_settings"]["model"],
            "old-model"
        );
        assert_eq!(cp["first_window_id"], "w-first");
        assert_eq!(cp["previous_window_id"], "w-prev");
        assert!(cp.get("window_number").is_none());
    }

    #[test]
    fn plan_b_emits_checkpoint_when_only_guardian_history_needs_sanitizing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let active = write(
            root,
            OWNER_ID,
            &lines(&[
                meta(OWNER_ID, None),
                json!({
                    "type": "compacted",
                    "ordinal": 1,
                    "payload": {
                        "message": "",
                        "replacement_history": [
                            {"type": "message", "role": "user", "content": []}
                        ],
                        "guardian_history": [
                            {"type": "message", "role": "user", "content": []},
                            {"type": "reasoning", "encrypted_content": "g-enc"}
                        ]
                    }
                }),
                json!({
                    "type": "event_msg",
                    "ordinal": 2,
                    "timestamp": "2025-01-01T00:00:00Z",
                    "payload": {
                        "type": "thread_settings_applied",
                        "thread_id": OWNER_ID,
                        "thread_settings": {"model": "current"}
                    }
                }),
            ]),
        );

        let plan = plan_append(root, OWNER_ID, &active).unwrap();
        assert_eq!(plan.omitted, 1);
        let cp = plan
            .checkpoint
            .expect("必须生成检查点以清洗 guardian_history");
        assert_eq!(cp["guardian_history"].as_array().unwrap().len(), 1);
        assert_eq!(cp["replacement_history"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn plan_b_fails_closed_on_unknown_keys_or_invalid_shapes() {
        assert!(!is_unsupported_checkpoint_payload(&json!({
            "retained_context": {"user_messages": []},
            "guardian_history": [{"type": "message"}],
            "resume_metadata": {"dynamic_tools": []}
        })));
        assert!(is_unsupported_checkpoint_payload(&json!({
            "retained_context": {"unknown_key": 1}
        })));
        assert!(is_unsupported_checkpoint_payload(&json!({
            "resume_metadata": {"unknown_meta": true}
        })));
        assert!(is_unsupported_checkpoint_payload(&json!({
            "guardian_history": "not-an-array"
        })));
        assert!(is_unsupported_checkpoint_payload(&json!({
            "guardian_history": [123]
        })));

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, bad_payload) in [
            (
                "bad-rc",
                json!({"message": "", "replacement_history": [], "retained_context": {"unknown_key": 1}}),
            ),
            (
                "bad-rm",
                json!({"message": "", "replacement_history": [], "resume_metadata": {"unknown_meta": 1}}),
            ),
            (
                "bad-gh",
                json!({"message": "", "replacement_history": [], "guardian_history": {"not": "array"}}),
            ),
        ] {
            let active = write(
                root,
                name,
                &lines(&[
                    meta(name, None),
                    json!({"type": "compacted", "ordinal": 1, "payload": bad_payload}),
                    json!({
                        "type": "event_msg",
                        "ordinal": 2,
                        "timestamp": "2025-01-01T00:00:00Z",
                        "payload": {
                            "type": "thread_settings_applied",
                            "thread_id": name,
                            "thread_settings": {"model": "current"}
                        }
                    }),
                ]),
            );
            assert!(
                plan_append(root, name, &active).is_err(),
                "{name} must fail closed"
            );
        }
    }
}
