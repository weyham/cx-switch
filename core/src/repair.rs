//! 离线 rollout 诊断与修复：扫描/改写历史坏条目、离线图片瘦身、血缘字节偏移回填与分页历史投影重置。
//!
//! 代理只在**请求边界**改写；本模块处理离线场景，判定与改写规则直接复用 `rewrite.rs`，
//! 保证与代理出口一致：
//!
//!   1. 孤儿注入条目（`function_call_output`，缺 `call_id`，有 `name`/`namespace`）
//!      → 改写成带来源标注的 user 消息；
//!   2. 旧形状 `web_search_call`（`action.query`，无 `queries`）
//!      → 改写成一条"历史记录"说明（默认），或 drop 直接删；
//!   3. 空文本消息 / 空 reasoning（跨 provider 加密残留）→ 整条丢弃；
//!   4. 工具回合夹层 / 缺 output → output 移到 call 后 / 补 `aborted`
//!      （检测规则复用 rewrite::detect_tool_round_issues，与请求出口一致）。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::rewrite::{
    detect_tool_round_issues, is_empty_reasoning, is_empty_text_message, is_legacy_web_search,
    is_orphan_injected_output,
};

/// 从用户输入里提取 thread id：接受 `codex://threads/<id>`、裸 id、或 rollout 文件路径。
pub fn parse_thread_id(input: &str) -> String {
    let t = input.trim().trim_matches(['"', '\'']);
    if let Some(rest) = t.strip_prefix("codex://threads/") {
        return rest.trim_matches('/').to_string();
    }
    t.to_string()
}

/// 识别普通未压缩 `.jsonl` 分片（可原地改写；排除 `.bak`）。
pub fn is_writable_rollout_shard(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "jsonl") && !path.to_string_lossy().contains(".bak")
}

/// 识别 Zstandard 压缩的 `.jsonl.zst` 分片（仅可读诊断，禁止原地改写；排除 `.bak`）。
pub fn is_compressed_shard(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.ends_with(".jsonl.zst") && !name.contains(".bak")
}

/// 统一识别 rollout 分片（普通 `.jsonl` 与压缩 `.jsonl.zst`；排除 `.bak`）。
pub fn is_rollout_shard(path: &Path) -> bool {
    is_writable_rollout_shard(path) || is_compressed_shard(path)
}

/// 解压/读取分片文本的安全上限（512 MiB，防压缩炸弹）。
pub const MAX_SHARD_READ_BYTES: u64 = crate::codex_paths::MAX_SHARD_BYTES;

fn open_zstd_decoder(
    file: std::fs::File,
    path: &Path,
) -> Result<zstd::stream::read::Decoder<'static, std::io::BufReader<std::fs::File>>, String> {
    let mut decoder = zstd::stream::read::Decoder::new(file)
        .map_err(|e| format!("解压初始化失败 {}: {e}", path.display()))?;
    decoder
        .window_log_max(crate::codex_paths::ZSTD_WINDOW_LOG_MAX)
        .map_err(|e| format!("配置解压窗口失败 {}: {e}", path.display()))?;
    Ok(decoder)
}

/// 扫描与离线瘦身共用的可瘦身图片行判定（统一 `> 64 KB` 字节门槛）。
pub(crate) fn is_slimmable_image_line(line: &str, payload: &Value) -> bool {
    crate::rewrite::is_image_output(payload)
        && line.len() > crate::codex_paths::MIN_SLIMMABLE_IMAGE_LINE_BYTES
}

/// 分片短身份（仅取文件名 SHA-256 前 8 字节 hex，不含目录或本机路径）。
pub(crate) fn shard_short_ref(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    hex::encode(&Sha256::digest(name.as_bytes())[..8])
}

/// 稳定的单张图片 opaque id：分片短身份 + 物理行号 + `output` 数组下标。
pub(crate) fn image_id_for(shard_ref: &str, line_idx: usize, part_idx: usize) -> String {
    format!("{shard_ref}:{line_idx}:{part_idx}")
}

/// 若是含 `input_image` 的 `response_item` 行，返回 `(payload, timestamp)`（只解析一次 JSON）。
pub(crate) fn image_entry_of_line(line: &str) -> Option<(Value, Option<String>)> {
    if !line.contains("\"response_item\"") {
        return None;
    }
    let record = serde_json::from_str::<Value>(line).ok()?;
    if record.get("type").and_then(Value::as_str) != Some("response_item") {
        return None;
    }
    let ts = record
        .get("timestamp")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let payload = record.get("payload")?.clone();
    if crate::rewrite::is_image_output(&payload) {
        Some((payload, ts))
    } else {
        None
    }
}

/// 计算一组分片的内容指纹（文件名 + 原始字节 SHA-256，按文件名排序汇总）。
pub(crate) fn hash_shard_files(files: &[PathBuf]) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut ordered: Vec<&PathBuf> = files.iter().collect();
    ordered.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    let mut outer = Sha256::new();
    for p in ordered {
        let mut f = std::fs::File::open(p).map_err(|_| "读取分片失败".to_string())?;
        let mut inner = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|_| "读取分片失败".to_string())?;
            if n == 0 {
                break;
            }
            inner.update(&buf[..n]);
        }
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        outer.update((name.len() as u64).to_le_bytes());
        outer.update(name.as_bytes());
        outer.update(inner.finalize());
    }
    Ok(hex::encode(outer.finalize()))
}

/// 读取分片的首行文本（自动支持 `.jsonl` 与 `.jsonl.zst`）。
pub fn read_shard_first_line(path: &Path) -> Result<String, String> {
    use std::io::{BufRead, Read};
    let file =
        std::fs::File::open(path).map_err(|e| format!("打开失败 {}: {e}", path.display()))?;
    let reader: Box<dyn Read> = if is_compressed_shard(path) {
        Box::new(open_zstd_decoder(file, path)?)
    } else {
        Box::new(file)
    };
    let mut line = String::new();
    let mut buf = std::io::BufReader::new(reader.take(crate::codex_paths::MAX_LINE_BYTES));
    buf.read_line(&mut line)
        .map_err(|e| format!("读取首行失败 {}: {e}", path.display()))?;
    while line.ends_with(['\n', '\r']) {
        line.pop();
    }
    Ok(line)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FirstLineReadError {
    /// 首行内容字节数超过上限仍未遇到换行，拒绝截断后当完整首行解析。
    TooLong,
    /// 文件不可读、为空、解压失败或非合法 UTF-8。
    Unreadable,
}

/// 严格完整读取分片首行（默认 `MAX_LINE_BYTES` 上限）：绝不把超限截断行冒充完整首行返回。
pub(crate) fn read_shard_first_line_strict(path: &Path) -> Result<String, FirstLineReadError> {
    read_shard_first_line_strict_limit(path, crate::codex_paths::MAX_LINE_BYTES)
}

pub(crate) fn read_shard_first_line_strict_limit(
    path: &Path,
    max_line_bytes: u64,
) -> Result<String, FirstLineReadError> {
    use std::io::{BufRead, Read};
    let file = std::fs::File::open(path).map_err(|_| FirstLineReadError::Unreadable)?;
    let reader: Box<dyn Read> = if is_compressed_shard(path) {
        Box::new(open_zstd_decoder(file, path).map_err(|_| FirstLineReadError::Unreadable)?)
    } else {
        Box::new(file)
    };
    let mut reader = std::io::BufReader::new(reader.take(max_line_bytes.saturating_add(1)));
    let mut raw = Vec::new();
    let n = reader
        .read_until(b'\n', &mut raw)
        .map_err(|_| FirstLineReadError::Unreadable)?;
    if n == 0 {
        return Err(FirstLineReadError::Unreadable);
    }
    if raw.len() as u64 > max_line_bytes && !raw.ends_with(b"\n") {
        return Err(FirstLineReadError::TooLong);
    }
    let mut line = String::from_utf8(raw).map_err(|_| FirstLineReadError::Unreadable)?;
    while line.ends_with(['\n', '\r']) {
        line.pop();
    }
    Ok(line)
}

/// 读取分片完整文本（自动支持 `.jsonl` 与 `.jsonl.zst`，带字节上限）。
pub fn read_shard_text_limited(path: &Path, max_bytes: u64) -> Result<String, String> {
    use std::io::Read;
    let file =
        std::fs::File::open(path).map_err(|e| format!("打开失败 {}: {e}", path.display()))?;
    let reader: Box<dyn Read> = if is_compressed_shard(path) {
        Box::new(open_zstd_decoder(file, path)?)
    } else {
        Box::new(file)
    };
    let mut buf = Vec::new();
    reader
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取失败 {}: {e}", path.display()))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!("分片超过安全读取上限：{}", path.display()));
    }
    String::from_utf8(buf).map_err(|_| format!("分片不是有效 UTF-8：{}", path.display()))
}

/// 计算分片解压后的字节长度（用于血缘偏移校验，避免把 `.zst` 压缩体积误判为越界）。
pub fn shard_uncompressed_len(path: &Path) -> Result<u64, String> {
    if !is_compressed_shard(path) {
        return path
            .metadata()
            .map(|m| m.len())
            .map_err(|e| format!("获取大小失败 {}: {e}", path.display()));
    }
    use std::io::Read;
    let file =
        std::fs::File::open(path).map_err(|e| format!("打开失败 {}: {e}", path.display()))?;
    let mut decoder = open_zstd_decoder(file, path)?;
    let mut total = 0u64;
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = decoder
            .read(&mut buf)
            .map_err(|e| format!("解压失败 {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_SHARD_READ_BYTES {
            return Err(format!("压缩分片解压后超过安全上限：{}", path.display()));
        }
    }
    Ok(total)
}

/// 血缘修复问题的结构化分类（替代脆弱的字符串匹配）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineageIssueKind {
    /// 父分片不存在，无法安全回填（非致命告警）。
    MissingParent,
    /// 目标分片为 `.jsonl.zst` 压缩分片，禁止原地改写（非致命提示）。
    CompressedShardSkipped,
    /// 父分片存在但找不到对应的 ordinal 边界。
    BoundaryNotFound,
    /// 读写或解压 IO 失败。
    IoFailed,
}

/// 一条结构化血缘修复问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageIssue {
    pub kind: LineageIssueKind,
    pub message: String,
}

impl LineageIssue {
    pub fn is_fatal(&self) -> bool {
        !matches!(
            self.kind,
            LineageIssueKind::MissingParent | LineageIssueKind::CompressedShardSkipped
        )
    }
}

impl std::fmt::Display for LineageIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// 按 history_base 记录的分片 id 精确定位文件。
///
/// history_base.thread_id 有两种形态：主 tid（目标是根分片，文件名以
/// `-<tid>` 结尾、无后缀）或分片后缀 id（文件名以 `_<id>` 结尾）。
/// 不能用 contains：后缀分片的文件名同样包含主 tid，遍历顺序不定时
/// 会匹配到自己或兄弟分片，chain() 因此断在第一个文件（实证：
/// 修复只覆盖最新分片，旧分片的坏条目永远修不到）。
fn find_by_thread_id_in(thread_id: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    let root_suffix = format!("-{thread_id}");
    let shard_suffix = format!("_{thread_id}");
    let mut matches: Vec<PathBuf> = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else if is_rollout_shard(&p)
                    && p.file_name().is_some_and(|n| {
                        let name = n.to_string_lossy();
                        let Some(stem) = name
                            .strip_suffix(".jsonl.zst")
                            .or_else(|| name.strip_suffix(".jsonl"))
                        else {
                            return false;
                        };
                        stem.ends_with(&root_suffix) || stem.ends_with(&shard_suffix)
                    })
                {
                    matches.push(p);
                }
            }
        }
    }
    matches.into_iter().next()
}

/// 沿 `history_base.thread_id` 往上找回所有分片（旧→新；会话根目录可注入）。
pub fn chain_with_roots(path: &Path, roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut current: Option<PathBuf> = Some(path.to_path_buf());
    while let Some(cur) = current {
        if files.contains(&cur) {
            break;
        }
        files.push(cur.clone());
        let Ok(first) = read_shard_first_line(&cur) else {
            break;
        };
        let Ok(meta) = serde_json::from_str::<Value>(&first) else {
            break;
        };
        let Some(thread_id) = meta
            .get("payload")
            .and_then(|p| p.get("history_base"))
            .and_then(|b| b.get("thread_id"))
            .and_then(Value::as_str)
        else {
            break;
        };
        current = find_by_thread_id_in(thread_id, roots);
    }
    files.reverse();
    files
}

#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub orphan: usize,
    pub web_search: usize,
    pub empty_message: usize,
    pub empty_reasoning: usize,
    pub tool_rounds: usize,
    /// 多智能体 agent_message（严格上游拒绝，归一为 assistant 消息）。
    pub agent_message: usize,
    /// 超大图片输出条目（function_call_output 含 base64 input_image，且条目
    /// 序列化体积 > 64 KB）。可离线瘦身（占位替换），不计入 total()——
    /// total() 只统计内容形态问题，图片瘦身是独立的可离线修复类。
    pub image_outputs: usize,
    /// 前几条样本（行号 + id/name 或 query），供结果展示。
    pub samples: Vec<String>,
}

impl ScanResult {
    /// 全部坏条目合计（六类确定性规则）。
    pub fn total(&self) -> usize {
        self.orphan
            + self.web_search
            + self.empty_message
            + self.empty_reasoning
            + self.tool_rounds
            + self.agent_message
    }
}

fn payload_of(line: &str) -> Option<Value> {
    if !line.contains("\"response_item\"") {
        return None;
    }
    let record = serde_json::from_str::<Value>(line).ok()?;
    if record.get("type").and_then(Value::as_str) != Some("response_item") {
        return None;
    }
    record.get("payload").cloned()
}

#[cfg(test)]
thread_local! {
    static TEST_SCAN_FILE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_IMAGE_COUNT_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_test_io_counters() {
    TEST_SCAN_FILE_CALLS.with(|c| c.set(0));
    TEST_IMAGE_COUNT_SCANS.with(|c| c.set(0));
}

/// 返回 `(scan_file 全内容扫描次数, 轻量图片计数扫描次数)`（线程局部，并行测试互不影响）。
#[cfg(test)]
pub(crate) fn test_io_counters() -> (usize, usize) {
    (
        TEST_SCAN_FILE_CALLS.with(std::cell::Cell::get),
        TEST_IMAGE_COUNT_SCANS.with(std::cell::Cell::get),
    )
}

/// 扫描一个文件里的坏条目（支持 `.jsonl` 与 `.jsonl.zst` 只读诊断）。
pub fn scan_file(path: &Path) -> ScanResult {
    #[cfg(test)]
    TEST_SCAN_FILE_CALLS.with(|c| c.set(c.get() + 1));
    let mut result = ScanResult::default();
    let Ok(text) = read_shard_text_limited(path, MAX_SHARD_READ_BYTES) else {
        return result;
    };
    let mut payloads: Vec<Value> = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let Some(payload) = payload_of(line) else {
            continue;
        };
        if is_orphan_injected_output(&payload) {
            result.orphan += 1;
            if result.samples.len() < 5 {
                result.samples.push(format!(
                    "行 {}: 孤儿注入 id={} name={}",
                    number + 1,
                    payload.get("id").and_then(Value::as_str).unwrap_or("?"),
                    payload.get("name").and_then(Value::as_str).unwrap_or("?"),
                ));
            }
        } else if is_legacy_web_search(&payload) {
            result.web_search += 1;
            if result.samples.len() < 5 {
                let q = payload
                    .get("action")
                    .and_then(|a| a.get("query"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                result
                    .samples
                    .push(format!("行 {}: 旧搜索 query={:?}", number + 1, q));
            }
        } else if is_empty_text_message(&payload) {
            result.empty_message += 1;
            if result.samples.len() < 5 {
                result
                    .samples
                    .push(format!("行 {}: 空文本消息", number + 1));
            }
        } else if crate::rewrite::is_agent_message(&payload) {
            result.agent_message += 1;
            if result.samples.len() < 5 {
                result.samples.push(format!(
                    "行 {}: agent_message author={}",
                    number + 1,
                    payload.get("author").and_then(Value::as_str).unwrap_or("?"),
                ));
            }
        } else if is_empty_reasoning(&payload) {
            result.empty_reasoning += 1;
            if result.samples.len() < 5 {
                result
                    .samples
                    .push(format!("行 {}: 空 reasoning", number + 1));
            }
        }
        if is_slimmable_image_line(line, &payload) {
            result.image_outputs += 1;
            if result.samples.len() < 5 {
                let cid = payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                result.samples.push(format!(
                    "行 {}: 图片输出 call_id={cid}（{:.1} MB）",
                    number + 1,
                    line.len() as f64 / 1024.0 / 1024.0
                ));
            }
        }
        payloads.push(payload);
    }
    result.tool_rounds = detect_tool_round_issues(&payloads).len();
    if result.tool_rounds > 0 && result.samples.len() < 5 {
        result
            .samples
            .push(format!("工具回合需修补 {} 处", result.tool_rounds));
    }
    result
}

/// 仅统计可瘦身图片行数：结果与 `scan_file(path).image_outputs` 完全一致，
/// 但不解析未超阈值的小行、不累计全部 payload、不执行无关的内容形态与工具回合检测。
pub(crate) fn count_slimmable_images(path: &Path) -> usize {
    #[cfg(test)]
    TEST_IMAGE_COUNT_SCANS.with(|c| c.set(c.get() + 1));
    let Ok(text) = read_shard_text_limited(path, MAX_SHARD_READ_BYTES) else {
        return 0;
    };
    text.lines()
        .filter(|line| {
            line.len() > crate::codex_paths::MIN_SLIMMABLE_IMAGE_LINE_BYTES
                && payload_of(line).is_some_and(|p| is_slimmable_image_line(line, &p))
        })
        .count()
}

/// 图片瘦身（离线）结果。
#[derive(Debug, Default)]
pub struct SlimImagesReport {
    /// 被改写的分片。
    pub files: Vec<PathBuf>,
    /// 替换为占位文本的图片条数。
    pub slimmed: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub backups: Vec<PathBuf>,
    /// 血缘回填明细（瘦身改变分片字节长度后必须回填子分片偏移）。
    pub lineage_backfills: Vec<String>,
    pub lineage_errors: Vec<String>,
}

/// 离线图片瘦身：把线程 rollout 里的 `input_image`（`view_image` 的 base64
/// 结果）按时间从旧到新替换为占位文本，保留最近 `keep_recent` 张。
///
/// 与请求出口的实时瘦身（rewrite::slim_oversized_images）互补：出口只救当下
/// 这一次请求，rollout 本体不变，下一次请求要重做一遍；离线修复直接改写
/// rollout（备份 + 血缘回填），一劳永逸。仅处理 Codex 未运行时（同其它
/// 静态修复的窗口约束）。
pub fn slim_thread_images(
    thread_id: &str,
    roots: &[PathBuf],
    keep_recent: usize,
) -> Result<SlimImagesReport, String> {
    slim_thread_images_inner(thread_id, roots, SlimTarget::KeepRecent(keep_recent))
}

/// 按显式 `image_id` 集合执行离线图片瘦身：仅改写选中的图片部分。
/// 执行前复核分片内容指纹与预览一致；不一致或空选择均不改写任何文件。
pub fn slim_thread_images_selected(
    thread_id: &str,
    roots: &[PathBuf],
    selected_ids: &std::collections::BTreeSet<String>,
    expected_fingerprint: &str,
) -> Result<SlimImagesReport, String> {
    if selected_ids.is_empty() {
        return Ok(SlimImagesReport::default());
    }
    let all_files = collect_thread_files(roots, thread_id);
    if hash_shard_files(&all_files)? != expected_fingerprint {
        return Err("分片内容在入队后已变化，请重新预览后提交".to_string());
    }
    slim_thread_images_inner(thread_id, roots, SlimTarget::Explicit(selected_ids))
}

#[derive(Clone, Copy)]
enum SlimTarget<'a> {
    KeepRecent(usize),
    Explicit(&'a std::collections::BTreeSet<String>),
}

fn slim_thread_images_inner(
    thread_id: &str,
    roots: &[PathBuf],
    target: SlimTarget<'_>,
) -> Result<SlimImagesReport, String> {
    let mut report = SlimImagesReport::default();
    let files: Vec<PathBuf> = collect_thread_files(roots, thread_id)
        .into_iter()
        .filter(|p| is_writable_rollout_shard(p))
        .collect();
    if files.is_empty() {
        return Err(format!("找不到 {thread_id} 对应的可写 rollout 文件"));
    }

    // 第一遍：读取分片文本并确定要替换的位置集合（不触碰未命中的行）。
    struct ImgEntry {
        file: usize,
        line: usize,
    }
    let mut entries: Vec<ImgEntry> = Vec::new();
    let mut explicit_parts: std::collections::HashMap<
        (usize, usize),
        std::collections::BTreeSet<usize>,
    > = std::collections::HashMap::new();
    let mut file_lines: Vec<Vec<String>> = Vec::with_capacity(files.len());
    let shard_refs: Vec<String> = files.iter().map(|p| shard_short_ref(p)).collect();
    for (f_idx, path) in files.iter().enumerate() {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("读取失败 {}: {e}", path.display()))?;
        let lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
        for (i, line) in lines.iter().enumerate() {
            if let Some(ids) = match target {
                SlimTarget::Explicit(ids) => Some(ids),
                SlimTarget::KeepRecent(_) => None,
            } {
                if let Some((payload, _)) = image_entry_of_line(line) {
                    if let Some(parts) = payload.get("output").and_then(Value::as_array) {
                        for (out_idx, part) in parts.iter().enumerate() {
                            if part.get("type").and_then(Value::as_str) != Some("input_image") {
                                continue;
                            }
                            let id = image_id_for(&shard_refs[f_idx], i, out_idx);
                            if ids.contains(&id) {
                                explicit_parts
                                    .entry((f_idx, i))
                                    .or_default()
                                    .insert(out_idx);
                            }
                        }
                    }
                }
                continue;
            }
            if let Some(payload) = payload_of(line) {
                if is_slimmable_image_line(line, &payload) {
                    entries.push(ImgEntry {
                        file: file_lines.len(),
                        line: i,
                    });
                }
            }
        }
        file_lines.push(lines);
    }
    let to_slim_lines: std::collections::HashSet<(usize, usize)> = match target {
        SlimTarget::KeepRecent(keep_recent) => {
            let slimmable = entries.len().saturating_sub(keep_recent);
            if slimmable == 0 {
                return Ok(report);
            }
            entries[..slimmable]
                .iter()
                .map(|e| (e.file, e.line))
                .collect()
        }
        SlimTarget::Explicit(_) => {
            if explicit_parts.is_empty() {
                return Ok(report);
            }
            std::collections::HashSet::new()
        }
    };

    // 第二遍：逐分片改写（只有命中的分片才动盘），随后做血缘回填。
    for (file_idx, path) in files.iter().enumerate() {
        let lines = &file_lines[file_idx];
        let mut out: Vec<String> = Vec::with_capacity(lines.len());
        let mut changed = 0usize;
        let before: u64 = lines.iter().map(|l| l.len() as u64).sum();
        for (i, line) in lines.iter().enumerate() {
            let replacement = match target {
                SlimTarget::KeepRecent(_) => {
                    if !to_slim_lines.contains(&(file_idx, i)) {
                        None
                    } else {
                        payload_of(line)
                            .map(|payload| (crate::rewrite::slim_image_output(&payload), 1usize))
                    }
                }
                SlimTarget::Explicit(_) => {
                    let Some(parts) = explicit_parts.get(&(file_idx, i)) else {
                        out.push(line.clone());
                        continue;
                    };
                    let Some((payload, _)) = image_entry_of_line(line) else {
                        out.push(line.clone());
                        continue;
                    };
                    Some(crate::rewrite::slim_image_output_parts(&payload, parts))
                }
            };
            let Some((new_payload, replaced_n)) = replacement else {
                out.push(line.clone());
                continue;
            };
            let mut record: Value =
                serde_json::from_str(line.trim_end()).map_err(|e| e.to_string())?;
            record["payload"] = new_payload;
            out.push(serde_json::to_string(&record).map_err(|e| e.to_string())? + "\n");
            changed += replaced_n;
        }
        if changed == 0 {
            continue;
        }
        let after: u64 = out.iter().map(|l| l.len() as u64).sum();
        report.bytes_before += before;
        report.bytes_after += after;
        report.slimmed += changed;
        report.files.push(path.clone());
        let stamp = chrono_stamp();
        let bak = path.with_file_name(format!(
            "{}.bak-slim-{stamp}",
            path.file_name().unwrap().to_string_lossy()
        ));
        std::fs::copy(path, &bak).map_err(|e| format!("备份失败 {}: {e}", bak.display()))?;
        std::fs::write(path, out.concat())
            .map_err(|e| format!("写入失败 {}: {e}", path.display()))?;
        report.backups.push(bak);

        // 血缘回填：本分片变短后，直接子分片的 end_byte_offset 必须重算。
        if let Some(ref_id) = shard_ref_id(path) {
            for child in files.iter().skip(file_idx + 1) {
                let Some((base_ref, ord_excl, old_off)) = read_history_base(child) else {
                    continue;
                };
                if base_ref != ref_id {
                    continue;
                }
                match compute_base_offset(path, ord_excl) {
                    Ok(new_off) => match backfill_history_base(child, new_off) {
                        Ok((bak, _, _)) => report.lineage_backfills.push(format!(
                            "血缘回填 {}: end_byte_offset {old_off} -> {new_off}（备份 {}）",
                            child.display(),
                            bak.display()
                        )),
                        Err(e) if e == "offsets-equal" => {}
                        Err(e) => report
                            .lineage_errors
                            .push(format!("血缘回填失败 {}: {e}", child.display())),
                    },
                    Err(e) => report.lineage_errors.push(format!(
                        "血缘回填失败 {}: 父分片 {} 中{e}",
                        child.display(),
                        path.display()
                    )),
                }
            }
        }
    }
    Ok(report)
}
/// 离线修复后的投影重置：rollout 被改写（瘦身/血缘回填等）会改变分片字节
/// 长度，Codex 分页历史库的投影游标（next_rollout_byte_offset）可能随之
/// 越过文件 EOF，投影停摆——表现为「最近的对话在 UI 里消失」。
///
/// 处理：清除该线程全部身份（主 tid + 各分片 ref id）的派生投影
/// （items / turns / realtime / 游标）。Codex 下次访问该线程时自动从
/// rollout 链重新投影，全部历史恢复显示。历史库文件先备份。
pub fn reset_thread_projection(
    codex_home: &Path,
    thread_id: &str,
    roots: &[PathBuf],
) -> Result<(String, usize), String> {
    let db_path = codex_home.join("thread_history_1.sqlite");
    if !db_path.exists() {
        return Ok(("无分页历史库，跳过".to_string(), 0));
    }

    // 身份集合：主 tid + 线程链上每个分片的 ref id（fork 身份）。
    let mut identities: Vec<String> = vec![thread_id.to_string()];
    for path in collect_thread_files(roots, thread_id) {
        if let Some(ref_id) = shard_ref_id(&path) {
            if !identities.contains(&ref_id) {
                identities.push(ref_id);
            }
        }
    }

    let stamp = chrono_stamp();
    let bak = db_path.with_file_name(format!("thread_history_1.sqlite.bak-projection-{stamp}"));

    let mut conn = rusqlite::Connection::open(&db_path)
        .map_err(|e| format!("打开投影库失败 {}: {e}", db_path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| format!("设置投影库超时失败 {}: {e}", db_path.display()))?;

    // 对齐 migration/write.rs：使用 SQLite Backup API 生成包含 WAL 已提交页的一致性快照。
    {
        let mut dst = rusqlite::Connection::open(&bak)
            .map_err(|e| format!("创建备份库失败 {}: {e}", bak.display()))?;
        let backup_res = rusqlite::backup::Backup::new(&conn, &mut dst)
            .and_then(|b| b.run_to_completion(256, std::time::Duration::from_millis(10), None));
        if let Err(e) = backup_res {
            drop(dst);
            let _ = std::fs::remove_file(&bak);
            return Err(format!("一致性快照备份失败 {}: {e}", bak.display()));
        }
    }

    let placeholders = identities
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(", ");
    let mut deleted = 0usize;
    let mut detail = Vec::new();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("开启投影重置事务失败: {e}"))?;
    for table in [
        "thread_items",
        "thread_turns",
        "thread_realtime_items",
        "thread_history_projection_state",
    ] {
        let sql = format!("DELETE FROM {table} WHERE thread_id IN ({placeholders})");
        let n = tx
            .execute(&sql, rusqlite::params_from_iter(identities.iter()))
            .map_err(|e| format!("清理 {table} 失败: {e}"))?;
        detail.push(format!("{table}={n}"));
        deleted += n;
    }
    tx.commit()
        .map_err(|e| format!("提交投影重置事务失败: {e}"))?;
    conn.close().ok();
    let summary = format!(
        "投影重置（身份 {} 个，{}），备份 {}",
        identities.len(),
        detail.join(", "),
        bak.display()
    );
    Ok((summary, deleted))
}

/// 本地时间戳（yyyyMMdd-HHmmss），用于备份文件名。
fn chrono_stamp() -> String {
    jiff::Zoned::now().strftime("%Y%m%d-%H%M%S").to_string()
}

/// 从 rollout 文件名提取 `<tid>[_<suffix>]` 段；兼容带时间戳与无时间戳两种形态，
/// 以及 `.jsonl` / `.jsonl.zst` 双后缀。
fn shard_id_part(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".jsonl.zst")
        .or_else(|| name.strip_suffix(".jsonl"))?;
    let rest = stem.strip_prefix("rollout-")?;
    let bytes = rest.as_bytes();
    let has_ts = bytes.len() >= 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b'-'
        && bytes[16] == b'-'
        && bytes[19] == b'-';
    let id_part = if has_ts { &rest[20..] } else { rest };
    (!id_part.is_empty()).then_some(id_part)
}

/// 分片文件名中被 `history_base` 引用的 id：
/// - 带后缀分片（`rollout-[<ts>-]<tid>_<suffix>.jsonl[.zst]`）取 `<suffix>`；
/// - 根分片（`rollout-[<ts>-]<tid>.jsonl[.zst]`）取 `<tid>`。
pub fn shard_ref_id(path: &Path) -> Option<String> {
    let id_part = shard_id_part(path)?;
    Some(match id_part.split_once('_') {
        Some((_, suffix)) => suffix.to_string(),
        None => id_part.to_string(),
    })
}

/// 从 rollout 文件名提取主 owner id（`_` 之前的 `<tid>`；兼容带/不带时间戳与 `.zst`）。
pub fn shard_owner_id(path: &Path) -> Option<String> {
    let id_part = shard_id_part(path)?;
    id_part
        .split('_')
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 单一事实源：判定一条 `history_base` 引用是否属于可原地修复的血缘断链。
/// 压缩 `.jsonl.zst` 子分片禁止原地回填，父分片缺失无可靠边界，均不计入待修复项。
pub(crate) fn is_repairable_lineage_break(
    child_compressed: bool,
    end_byte_offset: u64,
    parent_size: Option<u64>,
) -> bool {
    !child_compressed && parent_size.is_some_and(|sz| end_byte_offset > sz)
}

/// 读取分片首行 session_meta 的 history_base（支持 `.jsonl` 与 `.jsonl.zst`）。
/// 返回 (引用的分片 id, end_ordinal_exclusive, end_byte_offset)。
pub fn read_history_base(path: &Path) -> Option<(String, u64, u64)> {
    let first = read_shard_first_line(path).ok()?;
    let record = serde_json::from_str::<Value>(&first).ok()?;
    let base = record.get("payload")?.get("history_base")?;
    Some((
        base.get("thread_id")?.as_str()?.to_string(),
        base.get("end_ordinal_exclusive")?.as_u64()?,
        base.get("end_byte_offset")?.as_u64()?,
    ))
}

/// 计算 history_base 在修复后父分片中的新字节偏移（支持 `.jsonl` 与 `.jsonl.zst`）：
/// 首条 ordinal >= end_ordinal_exclusive 记录的起始字节；找不到则退化为
/// 最后一条 ordinal < end_ordinal_exclusive 记录的结束偏移；都没有则报错
/// （绝不写猜测值——找不到边界就报错跳过）。
pub fn compute_base_offset(parent: &Path, end_ordinal_exclusive: u64) -> Result<u64, String> {
    let text = read_shard_text_limited(parent, MAX_SHARD_READ_BYTES)?;
    let data = text.as_bytes();
    let mut pos = 0usize;
    let mut last_before_end: Option<usize> = None;
    for chunk in data.split(|b| *b == b'\n') {
        let start = pos;
        pos += chunk.len() + 1; // 含换行
        if chunk.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(chunk) else {
            continue;
        };
        let Some(ordinal) = record.get("ordinal").and_then(Value::as_u64) else {
            continue;
        };
        if ordinal >= end_ordinal_exclusive {
            return Ok(start as u64);
        }
        last_before_end = Some(pos.min(data.len()));
    }
    last_before_end
        .map(|end| end as u64)
        .ok_or_else(|| format!("找不到 ordinal 边界 {end_ordinal_exclusive}"))
}

/// 回填子分片首行 history_base.end_byte_offset（只改首行，先备份；禁止原地改写 `.zst`）。
/// 返回 (备份路径, 旧值, 新值)。
pub fn backfill_history_base(child: &Path, new_offset: u64) -> Result<(PathBuf, u64, u64), String> {
    if is_compressed_shard(child) {
        return Err(format!("压缩分片禁止原地改写：{}", child.display()));
    }
    let data = std::fs::read(child).map_err(|e| format!("读取失败 {}: {e}", child.display()))?;
    let newline = data
        .iter()
        .position(|b| *b == b'\n')
        .ok_or_else(|| format!("{} 不是多行 JSONL", child.display()))?;
    let mut meta: Value = serde_json::from_slice(&data[..newline])
        .map_err(|e| format!("{} 首行解析失败: {e}", child.display()))?;
    let base = meta
        .get_mut("payload")
        .and_then(|p| p.get_mut("history_base"))
        .ok_or_else(|| format!("{} 没有 history_base", child.display()))?;
    let old_offset = base
        .get("end_byte_offset")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{} 的 history_base 缺 end_byte_offset", child.display()))?;
    if old_offset == new_offset {
        return Err("offsets-equal".to_string()); // 调用方视为 no-op
    }
    base["end_byte_offset"] = Value::from(new_offset);
    let stamp = chrono_stamp();
    let bak = child.with_file_name(format!(
        "{}.bak-lineage-{stamp}",
        child.file_name().unwrap().to_string_lossy()
    ));
    std::fs::copy(child, &bak).map_err(|e| format!("备份失败 {}: {e}", bak.display()))?;
    let mut out = serde_json::to_string(&meta)
        .map_err(|e| e.to_string())?
        .into_bytes();
    out.push(b'\n');
    out.extend_from_slice(&data[newline + 1..]);
    std::fs::write(child, &out).map_err(|e| format!("写入失败 {}: {e}", child.display()))?;
    Ok((bak, old_offset, new_offset))
}

/// 修复一个线程的血缘断链（③）：对每个分片的 history_base 链接校验
/// 「父分片存在且 end_byte_offset 不越界」，断链处按 ② 的回填逻辑修复。
/// 返回 (回填明细, 结构化问题明细)；绝不原地改写 `.jsonl.zst`，也绝不写猜测值。
pub fn repair_lineage_breaks(
    thread_id: &str,
    roots: &[PathBuf],
) -> (Vec<String>, Vec<LineageIssue>) {
    let files = collect_thread_files(roots, thread_id);
    let mut fixed = Vec::new();
    let mut issues = Vec::new();
    for child in &files {
        let Some((base_ref, ord_excl, old_off)) = read_history_base(child) else {
            continue;
        };
        let Some(parent) = files
            .iter()
            .find(|p| shard_ref_id(p).as_deref() == Some(base_ref.as_str()))
        else {
            issues.push(LineageIssue {
                kind: LineageIssueKind::MissingParent,
                message: format!(
                    "血缘断链 {}: 父分片 {base_ref} 缺失，无法回填",
                    child.display()
                ),
            });
            continue;
        };
        let parent_size = match shard_uncompressed_len(parent) {
            Ok(sz) => sz,
            Err(e) => {
                issues.push(LineageIssue {
                    kind: LineageIssueKind::IoFailed,
                    message: format!("血缘校验失败 {}: {e}", parent.display()),
                });
                continue;
            }
        };
        if old_off <= parent_size {
            continue; // 链完好
        }
        if is_compressed_shard(child) {
            issues.push(LineageIssue {
                kind: LineageIssueKind::CompressedShardSkipped,
                message: format!("血缘断链 {}: 压缩分片禁止原地回填", child.display()),
            });
            continue;
        }
        match compute_base_offset(parent, ord_excl) {
            Ok(new_off) => match backfill_history_base(child, new_off) {
                Ok((bak, _, _)) => fixed.push(format!(
                    "血缘回填 {}: end_byte_offset {old_off} -> {new_off}（备份 {}）",
                    child.display(),
                    bak.display()
                )),
                Err(e) if e == "offsets-equal" => {}
                Err(e) => issues.push(LineageIssue {
                    kind: LineageIssueKind::IoFailed,
                    message: format!("血缘回填失败 {}: {e}", child.display()),
                }),
            },
            Err(e) => issues.push(LineageIssue {
                kind: LineageIssueKind::BoundaryNotFound,
                message: format!(
                    "血缘回填失败 {}: 父分片 {} 中{e}",
                    child.display(),
                    parent.display()
                ),
            }),
        }
    }
    (fixed, issues)
}

/// 收集 roots 下所有文件名包含 tid 的 rollout 分片（含 `.jsonl` 与 `.jsonl.zst`），按 mtime 升序
///（父分片先处理：子分片的 history_base 偏移回填依赖父分片信息）。
pub fn collect_thread_files(roots: &[PathBuf], thread_id: &str) -> Vec<PathBuf> {
    let mut matches: Vec<PathBuf> = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else if is_rollout_shard(&p)
                    && p.file_name()
                        .is_some_and(|n| n.to_string_lossy().contains(thread_id))
                {
                    matches.push(p);
                }
            }
        }
    }
    matches.sort_by_key(|p| {
        (
            p.metadata().and_then(|m| m.modified()).ok(),
            p.file_name().map(|n| n.to_os_string()),
        )
    });
    matches
}

#[cfg(test)]
mod slim_count_tests {
    #[test]
    fn slim_image_count_matches_scan_file_on_boundary_and_decoys() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("a.jsonl");
        let zst = dir.path().join("b.jsonl.zst");
        let mk_img = |pad: usize| -> String {
            serde_json::json!({
                "type": "response_item",
                "payload": {"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_image", "image_url": format!("data:image/png;base64,{}", "A".repeat(pad))}]}
            })
            .to_string()
        };
        let mut lines = Vec::new();
        for pad in [100, 64_800, 65_000, 70_000] {
            lines.push(mk_img(pad));
        }
        // 超阈值但不是图片输出，以及包含转义字样行。
        lines.push(
            serde_json::json!({"type": "response_item", "payload": {"type": "message", "content": [{"type": "input_text", "text": format!("input_image {}", "x".repeat(70_000))}]}})
                .to_string(),
        );
        lines.push("not-json-with-input_image".to_string() + &"y".repeat(70_000));
        let body = lines.join("\r\n") + "\r\n";
        std::fs::write(&plain, body.as_bytes()).unwrap();
        std::fs::write(&zst, zstd::stream::encode_all(body.as_bytes(), 3).unwrap()).unwrap();
        for p in [&plain, &zst] {
            assert_eq!(
                super::count_slimmable_images(p),
                super::scan_file(p).image_outputs,
                "轻量计数必须与 scan_file.image_outputs 一致: {p:?}"
            );
        }
    }
}
