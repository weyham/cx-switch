//! Responses 条目级实时改写规则（孤儿注入 / agent_message / 空文本与空 reasoning /
//! 不可验证加密参考 / 旧搜索形状 / 工具回合修补）。

use regex::Regex;
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;

use super::RewriteReport;

const TEXT_PART_TYPES: [&str; 3] = ["input_text", "output_text", "text"];

static SOURCE_THREAD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<source_thread_id>\s*([^<\s]+)\s*</source_thread_id>").unwrap());

/// 对应 Python 的 str()，将 JSON 值转换为文本。
fn json_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// 对应 Python 的 `str(option)`：键不存在（None）→ "None"。
fn py_str(value: Option<&Value>) -> String {
    value.map(json_str).unwrap_or_else(|| "None".into())
}

/// 对应 Python 的真值判定：None/null/false/0/空串/空数组/空对象为 falsy。
fn is_falsy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => !*b,
        Some(Value::Number(n)) => {
            n.as_i64() == Some(0) || n.as_u64() == Some(0) || n.as_f64() == Some(0.0)
        }
        Some(Value::String(s)) => s.is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        Some(Value::Object(o)) => o.is_empty(),
    }
}

/// 由内容派生的稳定 id：同一段历史每次生成的报文逐字节一致。
pub fn stable_id(prefix: &str, parts: &[&str]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(parts.join("\0").as_bytes());
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{prefix}{}", &digest[..24])
}

/// 把条目的 `output` 归一化成 content parts（字符串 → 单个 input_text part）。
pub fn output_parts(output: &Value) -> Vec<Value> {
    match output {
        Value::String(s) => vec![json!({"type": "input_text", "text": s})],
        Value::Array(items) => items.iter().filter(|p| p.is_object()).cloned().collect(),
        Value::Null => vec![json!({"type": "input_text", "text": ""})],
        other => vec![json!({"type": "input_text", "text": json_str(other)})],
    }
}

/// 提取 `output` 里的纯文本（用于日志与来源标注解析，不用于改写正文）。
pub fn output_text(output: &Value) -> String {
    output_parts(output)
        .iter()
        .filter(|p| {
            p.get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| TEXT_PART_TYPES.contains(&t))
        })
        .map(|p| p.get("text").map(json_str).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 判定 Codex 注入的孤儿 function_call_output。
///
/// 条件：type 为 function_call_output、缺 call_id、且有 name 或 namespace。
/// 正常配对的工具输出必定带 call_id，因此不会被误判。
pub fn is_orphan_injected_output(item: &Value) -> bool {
    if !item.is_object() {
        return false;
    }
    if item.get("type").and_then(Value::as_str) != Some("function_call_output") {
        return false;
    }
    if !is_falsy(item.get("call_id")) {
        return false;
    }
    !is_falsy(item.get("name")) || !is_falsy(item.get("namespace"))
}

/// 判定多智能体（multi-agent v2）写进历史的 `agent_message` 条目。
///
/// Codex 多智能体协议把
/// 代理间消息以 `response_item` 落盘（type=agent_message，带 author/recipient），
/// 重建请求 input 时原样带上；严格上游（Kimi `/responses`）拒绝整个请求：
/// `item type "agent_message" is not supported`。
pub fn is_agent_message(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("agent_message")
}

/// `agent_message` → assistant `message`：正文逐字保留（content 各文本 part
/// 原样映射为 output_text），author/recipient 等协议包装不带入——协议信封
/// 已完整复制在正文文本里（"Message Type: …\nSender: …"），不丢对话语义。
pub fn agent_message_to_message(item: &Value) -> Value {
    let content = item
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .map(|part| {
                    let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                    json!({ "type": "output_text", "text": text })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({
        "type": "message",
        "id": stable_id("msg_am_", &[&py_str(item.get("id"))]),
        "role": "assistant",
        "content": content,
    })
}

/// 判定是否为文本类型且 `text` 严格为空串的分片。
fn is_empty_text_part(part: &Value) -> bool {
    matches!(
        part.get("type").and_then(Value::as_str),
        Some(t) if TEXT_PART_TYPES.contains(&t)
    ) && part.get("text").and_then(Value::as_str) == Some("")
}

/// 判定「空文本消息」：message 的所有 content part 均为文本类型且 text 为空串。
///
/// 这类条目由部分模型返回的空 final_answer 落盘形成（如真实会话中
/// 多条 `{"content":[{"type":"output_text","text":""}]}`）。
/// 严格上游（Kimi `/responses`）会拒绝整个请求：
/// `400 Invalid request: text content is empty`。空消息不携带任何信息，
/// 整条丢弃零语义损失；含非文本 part 或任一非空文本的条目不动（空分片由
/// [`strip_empty_text_parts`] 单独剔除）。
/// 判定「空文本消息」（离线修复复用本判定）。
pub fn is_empty_text_message(item: &Value) -> bool {
    if item.get("type").and_then(Value::as_str) != Some("message") {
        return false;
    }
    let Some(content) = item.get("content").and_then(Value::as_array) else {
        return false;
    };
    if content.is_empty() {
        return false;
    }
    content.iter().all(is_empty_text_part)
}

/// 剔除 `message.content`、`function_call_output.output` 与
/// `custom_tool_call_output.output` 数组中的空文本分片。
///
/// 仅当剔除后至少仍保留 1 个非空文本或非文本分片时执行，避免产生空数组或破坏
/// 工具回合配对；返回 `(改写后条目, 剔除分片数)`。
pub fn strip_empty_text_parts(item: &Value) -> Option<(Value, u32)> {
    let field = match item.get("type").and_then(Value::as_str)? {
        "message" => "content",
        "function_call_output" | "custom_tool_call_output" => "output",
        _ => return None,
    };
    let parts = item.get(field).and_then(Value::as_array)?;
    let empty_count = parts.iter().filter(|p| is_empty_text_part(p)).count();
    if empty_count == 0 || empty_count == parts.len() {
        return None;
    }
    let mut out = item.clone();
    let filtered: Vec<Value> = parts
        .iter()
        .filter(|p| !is_empty_text_part(p))
        .cloned()
        .collect();
    out[field] = Value::Array(filtered);
    Some((out, empty_count as u32))
}

/// 判定「空 reasoning」：content / summary 里没有任何可读文本（part 为空数组、
/// 文本 part 全部为空串或缺 text 键）。这类条目是跨 provider 会话里残留的
/// **加密 reasoning**（`encrypted_content` 只有原加密方才能解开，Kimi / DeepSeek /
/// GLM 读到的是空 assistant 内容）——Kimi 报
/// `400 message at position N with role 'assistant' must not be empty`。
/// 对无法解密的上游整条丢弃零语义损失；带明文 reasoning_text / summary 的条目不动。
/// 判定「空 reasoning」（离线修复复用本判定）。
pub fn is_empty_reasoning(item: &Value) -> bool {
    if item.get("type").and_then(Value::as_str) != Some("reasoning") {
        return false;
    }
    fn readable_text(parts: &[Value]) -> usize {
        parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .map(str::len)
            .sum()
    }
    let content = item
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let summary = item
        .get("summary")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    readable_text(content) + readable_text(summary) == 0
}

/// 判断 `encrypted_content` 是否是跨 provider 会话残留的本地参考值。
///
/// 真实 provider 加密内容是不透明长 blob；`UUID-0` 这种形态是部分
/// provider 在 Responses 兼容响应里返回的 response-id 式引用。它只有
/// 原 provider 能理解，切换模型/提供商后再回放会触发校验失败。
fn is_unverifiable_encrypted_content(value: &str) -> bool {
    let Some((candidate, ordinal)) = value.rsplit_once('-') else {
        return false;
    };
    !ordinal.is_empty()
        && ordinal.bytes().all(|b| b.is_ascii_digit())
        && uuid::Uuid::parse_str(candidate).is_ok()
}

/// 删除跨 provider 不可验证的 `encrypted_content`。
///
/// 只处理带有可读明文（`content` / `summary`）的 reasoning；没有任何
/// 可读内容的条目仍由 `is_empty_reasoning` 整条删除，不会留下空条目。
pub fn strip_unverifiable_encrypted_content(item: &Value) -> Option<Value> {
    strip_unverifiable_encrypted_content_with_opaque(item, false)
}

/// 删除跨 provider 不可验证的 `encrypted_content`。
///
/// 当 `strip_opaque` 为 `true` 时，带有可读明文（`content` / `summary`）的
/// reasoning 上任意非空 `encrypted_content` 都会被移除（用于严格跨提供商回放）。
pub fn strip_unverifiable_encrypted_content_with_opaque(
    item: &Value,
    strip_opaque: bool,
) -> Option<Value> {
    if item.get("type").and_then(Value::as_str) != Some("reasoning") {
        return None;
    }
    let encrypted = item.get("encrypted_content").and_then(Value::as_str)?;
    if !strip_opaque && !is_unverifiable_encrypted_content(encrypted) {
        return None;
    }
    if encrypted.is_empty() {
        return None;
    }

    let content = item
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let summary = item
        .get("summary")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let readable_item = json!({"type": "reasoning", "content": content, "summary": summary});
    if !is_empty_reasoning(&readable_item) {
        let mut stripped = item.clone();
        stripped
            .as_object_mut()
            .expect("reasoning item must be an object")
            .remove("encrypted_content");
        return Some(stripped);
    }
    None
}

/// 从注入条目的信封里取出 `<source_thread_id>`。
pub fn source_thread_id(item: &Value) -> Option<String> {
    let text = output_text(item.get("output").unwrap_or(&Value::Null));
    SOURCE_THREAD_RE.captures(&text).map(|c| c[1].to_string())
}

/// A+ 来源标注：把被丢弃的 name/namespace/来源线程以事实文本补回。
pub fn provenance_header(item: &Value) -> String {
    let via = if is_falsy(item.get("name")) {
        "unknown".to_string()
    } else {
        json_str(item.get("name").unwrap())
    };
    let namespace = if is_falsy(item.get("namespace")) {
        "unknown".to_string()
    } else {
        json_str(item.get("namespace").unwrap())
    };
    let source = source_thread_id(item);
    let source_field = source.clone().unwrap_or_else(|| "unknown".into());
    let link = source
        .map(|s| format!("codex://threads/{s}"))
        .unwrap_or_else(|| "unknown".into());
    format!(
        "[跨任务消息 · via={via} · namespace={namespace} · source_thread={source_field} · link={link}]"
    )
}

/// 把孤儿注入条目改写成 user 消息：正文逐字保留，可选前置来源标注。
pub fn orphan_to_user_message(item: &Value, include_header: bool) -> Value {
    let raw_id = item.get("id").map(json_str).unwrap_or_default();
    let message_id = if raw_id.starts_with("msg_") {
        raw_id
    } else {
        let source = if !raw_id.is_empty() {
            raw_id.clone()
        } else {
            output_text(item.get("output").unwrap_or(&Value::Null))
        };
        stable_id("msg_", &[&source])
    };

    let mut content: Vec<Value> = Vec::new();
    if include_header {
        content.push(json!({"type": "input_text", "text": provenance_header(item)}));
    }
    content.extend(output_parts(item.get("output").unwrap_or(&Value::Null)));

    let mut message = Map::new();
    message.insert("type".into(), json!("message"));
    message.insert("id".into(), json!(message_id));
    message.insert("role".into(), json!("user"));
    message.insert("content".into(), Value::Array(content));
    if let Some(md) = item.get("internal_chat_message_metadata_passthrough") {
        if !is_falsy(Some(md)) {
            message.insert(
                "internal_chat_message_metadata_passthrough".into(),
                md.clone(),
            );
        }
    }
    Value::Object(message)
}

/// 判定"旧形状"的 web_search_call（只带 action.query）。
pub fn is_legacy_web_search(item: &Value) -> bool {
    if !item.is_object() {
        return false;
    }
    if item.get("type").and_then(Value::as_str) != Some("web_search_call") {
        return false;
    }
    let Some(action) = item.get("action") else {
        return false;
    };
    if !action.is_object() {
        return false;
    }
    if action.get("type").and_then(Value::as_str) != Some("search") {
        return false;
    }
    action.get("query").is_some() && action.get("queries").is_none()
}

/// 把搜索痕迹改写成一条说明性消息（不伪造工具调用、不伪造 reasoning）。
pub fn web_search_note_message(item: &Value) -> Value {
    let query = item["action"]
        .get("query")
        .map(json_str)
        .unwrap_or_default();
    let text = format!("[历史记录] 本会话早期执行过一次联网搜索：{query}");
    json!({
        "type": "message",
        "id": stable_id("msg_ws_", &[&py_str(item.get("id")), &query]),
        "role": "user",
        "content": [{"type": "input_text", "text": text}],
    })
}

/// 把搜索痕迹改写成「reasoning + queries 调用」对（需要合成 reasoning 文本）。
pub fn web_search_normalized_items(item: &Value) -> Vec<Value> {
    let query = item["action"]
        .get("query")
        .map(json_str)
        .unwrap_or_default();
    let reasoning = json!({
        "type": "reasoning",
        "id": stable_id("rs_shim_", &[&py_str(item.get("id")), &query]),
        "summary": [{"type": "summary_text", "text": format!("检索历史：{query}")}],
        "content": [{"type": "reasoning_text", "text": format!("检索历史：{query}")}],
    });
    let mut call = item.clone();
    call["action"] = json!({"type": "search", "queries": [query]});
    vec![reasoning, call]
}

fn call_id_of(item: &Value) -> Option<&str> {
    item.get("call_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn is_tool_round_item(item: &Value) -> bool {
    matches!(
        item.get("type").and_then(Value::as_str),
        Some("function_call" | "function_call_output")
    )
}

/// 为缺失结果的 call 合成明确的 `aborted` 结果（离线修复复用）。
pub fn synthetic_aborted_output(call: &Value) -> Value {
    let call_id = call_id_of(call).unwrap_or_default();
    json!({
        "type": "function_call_output",
        "id": stable_id("fco_halcyon_", &[call_id]),
        "call_id": call_id,
        "output": "aborted",
    })
}

/// 工具回合检测结果：需要修补的 call（索引）→ 它的 output（索引；None = 缺失需补 aborted）。
/// 检测规则同时服务请求出口改写与离线 rollout 修复。
pub struct ToolRoundFix {
    pub call_idx: usize,
    pub output_idx: Option<usize>,
}

/// DeepSeek 的 Responses 校验把 `function_call`/`function_call_output` 视为工具回合；
/// reasoning/message 夹在中间会关闭回合，导致即使 output 存在也报 "No tool output found"。
/// 「需要修补」= call 与 output 之间有非工具回合条目，或 call 根本没有 output。
pub fn detect_tool_round_issues(items: &[Value]) -> Vec<ToolRoundFix> {
    let mut call_positions: HashMap<String, Vec<usize>> = HashMap::new();
    let mut output_positions: HashMap<String, usize> = HashMap::new();

    for (idx, item) in items.iter().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                if let Some(call_id) = call_id_of(item) {
                    call_positions
                        .entry(call_id.to_string())
                        .or_default()
                        .push(idx);
                }
            }
            Some("function_call_output") => {
                if let Some(call_id) = call_id_of(item) {
                    output_positions.entry(call_id.to_string()).or_insert(idx);
                }
            }
            _ => {}
        }
    }

    let mut fixes = Vec::new();
    for (call_id, positions) in &call_positions {
        let call_idx = positions[0];
        if let Some(&output_idx) = output_positions.get(call_id) {
            let dirty = if output_idx > call_idx {
                items[call_idx + 1..output_idx]
                    .iter()
                    .any(|item| !is_tool_round_item(item))
            } else {
                true
            };
            if dirty {
                fixes.push(ToolRoundFix {
                    call_idx,
                    output_idx: Some(output_idx),
                });
            }
        } else if positions.len() == 1 {
            fixes.push(ToolRoundFix {
                call_idx,
                output_idx: None,
            });
        }
    }
    fixes
}

/// 这里只在发现这种夹层或 call 确实没有 output 时修补：已有 output 移到 call 后，
/// 缺失 output 补一个明确的 `aborted` 结果；正常的并行调用顺序不变。
fn repair_tool_rounds(items: &[Value], report: &mut RewriteReport) -> Vec<Value> {
    let mut skip_outputs: HashSet<usize> = HashSet::new();
    let mut insert_after: HashMap<usize, Vec<Value>> = HashMap::new();
    let mut repaired = 0u32;
    let mut parallel_call_ids: HashSet<String> = HashSet::new();

    // 并行调用必须先连续排列所有 call，再按同样顺序连续排列所有 output。
    // 否则首个 output 会落在后续 call 后面，被严格上游判为缺失。
    let mut start = 0usize;
    while start < items.len() {
        if items[start]["type"] != "function_call" {
            start += 1;
            continue;
        }
        let mut end = start;
        while end + 1 < items.len() && items[end + 1]["type"] == "function_call" {
            end += 1;
        }
        if end > start {
            let calls = &items[start..=end];
            let ids: Vec<String> = calls
                .iter()
                .filter_map(call_id_of)
                .map(str::to_string)
                .collect();
            let ordered = ids.iter().enumerate().all(|(offset, id)| {
                items.get(end + 1 + offset).is_some_and(|item| {
                    item["type"] == "function_call_output" && call_id_of(item) == Some(id.as_str())
                })
            });
            if !ordered {
                for (offset, id) in ids.iter().enumerate() {
                    let output_idx =
                        items
                            .iter()
                            .enumerate()
                            .skip(end + 1)
                            .find_map(|(idx, item)| {
                                (item["type"] == "function_call_output"
                                    && call_id_of(item) == Some(id.as_str()))
                                .then_some(idx)
                            });
                    if let Some(output_idx) = output_idx {
                        skip_outputs.insert(output_idx);
                        insert_after
                            .entry(end)
                            .or_default()
                            .push(items[output_idx].clone());
                    } else {
                        insert_after
                            .entry(end)
                            .or_default()
                            .push(synthetic_aborted_output(&calls[offset]));
                    }
                    repaired += 1;
                }
            }
            parallel_call_ids.extend(ids);
        }
        start = end + 1;
    }

    let fixes = detect_tool_round_issues(items).into_iter().filter(|fix| {
        call_id_of(&items[fix.call_idx]).is_none_or(|id| !parallel_call_ids.contains(id))
    });

    for fix in fixes {
        let call_idx = fix.call_idx;
        let call = &items[call_idx];
        if let Some(output_idx) = fix.output_idx {
            if skip_outputs.insert(output_idx) {
                insert_after
                    .entry(call_idx)
                    .or_default()
                    .push(items[output_idx].clone());
                repaired += 1;
            }
        } else {
            insert_after
                .entry(call_idx)
                .or_default()
                .push(synthetic_aborted_output(call));
            repaired += 1;
        }
    }

    if repaired == 0 {
        return items.to_vec();
    }
    report.tool_rounds_repaired += repaired;

    let mut rewritten = Vec::with_capacity(items.len() + repaired as usize);
    for (idx, item) in items.iter().enumerate() {
        if skip_outputs.contains(&idx) {
            continue;
        }
        rewritten.push(item.clone());
        if let Some(inserted) = insert_after.get(&idx) {
            rewritten.extend(inserted.iter().cloned());
        }
    }
    rewritten
}

/// 判定 `function_call` 的工具名缺失、非字符串、空串或纯空白。
/// 只看 `function_call.name`；`name` 正常但 `call_id` 为空属于上游可接受形状，不命中。
fn is_empty_name_function_call(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("function_call")
        && item
            .get("name")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
}

/// 原样提取文本字段：字符串逐字保留（不去除首尾空白），其他非 null JSON 值序列化为 JSON 文本。
fn verbatim_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(v) if !v.is_null() => v.to_string(),
        _ => String::new(),
    }
}

fn with_passthrough_metadata(item: &Value, mut message: Value) -> Value {
    if let Some(md) = item.get("internal_chat_message_metadata_passthrough") {
        if !is_falsy(Some(md)) {
            message["internal_chat_message_metadata_passthrough"] = md.clone();
        }
    }
    message
}

/// 预先计算需要随空 name 调用一并转为说明文本的 `function_call_output` 下标。
/// 配对存在歧义时保守处理：绝不把正常工具调用的输出改写成说明文本。
fn plan_empty_name_output_conversions(items: &[Value]) -> HashSet<usize> {
    let mut to_convert = HashSet::new();
    if !items.iter().any(is_empty_name_function_call) {
        return to_convert;
    }

    let mut normal_cids: HashSet<&str> = HashSet::new();
    let mut cid_outputs: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                if !is_empty_name_function_call(item) {
                    if let Some(cid) = call_id_of(item) {
                        normal_cids.insert(cid);
                    }
                }
            }
            Some("function_call_output") => {
                if let Some(cid) = call_id_of(item) {
                    cid_outputs.entry(cid).or_default().push(idx);
                }
            }
            _ => {}
        }
    }

    // 非空 call_id：仅在该 call_id 未被正常 name 调用占用时，按序消费同名输出（每个输出只消费一次）。
    let mut cid_cursor: HashMap<&str, usize> = HashMap::new();
    for item in items.iter().filter(|i| is_empty_name_function_call(i)) {
        if let Some(cid) = call_id_of(item) {
            if normal_cids.contains(cid) {
                continue;
            }
            if let Some(outputs) = cid_outputs.get(cid) {
                let cursor = cid_cursor.entry(cid).or_insert(0);
                if let Some(&out_idx) = outputs.get(*cursor) {
                    to_convert.insert(out_idx);
                    *cursor += 1;
                }
            }
        }
    }

    // 空 call_id：所有空 call_id 的 call（含正常 name）按出现顺序入队，空 call_id 的 output
    // 依序弹出配对；只有配到空 name 调用时才转换该 output。无前置未配对调用的 output 保持原样。
    let mut pending_empty_calls: VecDeque<bool> = VecDeque::new();
    for (idx, item) in items.iter().enumerate() {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") if call_id_of(item).is_none() => {
                pending_empty_calls.push_back(is_empty_name_function_call(item));
            }
            Some("function_call_output") if call_id_of(item).is_none() => {
                if let Some(true) = pending_empty_calls.pop_front() {
                    to_convert.insert(idx);
                }
            }
            _ => {}
        }
    }

    to_convert
}

/// 把空工具名的 `function_call` 及其可归属输出转为普通 user 说明消息，逐字保留原文。
///
/// 说明消息缓冲到当前连续工具块边界再插入，避免插在正常并行 calls 与 outputs 之间
/// 触发后续 `repair_tool_rounds` 重排或误补 `aborted`；也不为无结果的空 name 调用伪造输出。
/// 转换产物均为普通非空文本 message，重复执行幂等。
fn normalize_empty_name_function_calls(items: &[Value], report: &mut RewriteReport) -> Vec<Value> {
    let to_convert_outputs = plan_empty_name_output_conversions(items);
    if to_convert_outputs.is_empty() && !items.iter().any(is_empty_name_function_call) {
        return items.to_vec();
    }

    let mut out: Vec<Value> = Vec::with_capacity(items.len());
    let mut pending_notes: Vec<Value> = Vec::new();
    let mut converted_count = 0u32;
    for (idx, item) in items.iter().enumerate() {
        if !is_tool_round_item(item) {
            out.append(&mut pending_notes);
            out.push(item.clone());
            continue;
        }

        if is_empty_name_function_call(item) {
            let args = verbatim_text(item.get("arguments"));
            let text = format!(
                "历史工具调用未执行（工具名为空），未猜测或补写工具名，也未自动执行；原始 arguments 原样保留：\n{args}"
            );
            let ordinal = converted_count.to_string();
            converted_count += 1;
            let msg = json!({
                "type": "message",
                "id": stable_id("msg_fnname_", &[&verbatim_text(item.get("id")), &args, &ordinal]),
                "role": "user",
                "content": [{"type": "input_text", "text": text}],
            });
            pending_notes.push(with_passthrough_metadata(item, msg));
            report.empty_function_names_normalized += 1;
        } else if to_convert_outputs.contains(&idx) {
            let output = verbatim_text(item.get("output"));
            let text = format!(
                "历史工具调用未执行（工具名为空），对应历史输出原样保留（未重新执行）：\n{output}"
            );
            let ordinal = converted_count.to_string();
            converted_count += 1;
            let msg = json!({
                "type": "message",
                "id": stable_id(
                    "msg_fnout_",
                    &[&verbatim_text(item.get("id")), &verbatim_text(item.get("call_id")), &output, &ordinal],
                ),
                "role": "user",
                "content": [{"type": "input_text", "text": text}],
            });
            pending_notes.push(with_passthrough_metadata(item, msg));
            report.empty_function_names_normalized += 1;
        } else {
            out.push(item.clone());
        }
    }
    out.append(&mut pending_notes);
    out
}

/// 带 `strip_encrypted_reasoning` 开关的 `input[]` 条目级改写。
pub fn rewrite_input_items_with_options(
    items: &[Value],
    web_search: &str,
    web_search_note_max: usize,
    include_header: bool,
    strip_encrypted_reasoning: bool,
) -> (Vec<Value>, RewriteReport) {
    let mut report = RewriteReport::default();
    let legacy_count = items.iter().filter(|i| is_legacy_web_search(i)).count();
    let mut effective_mode = web_search.to_string();
    if web_search == "note" && legacy_count > web_search_note_max {
        effective_mode = "drop".to_string();
        report.notes.push(format!(
            "旧搜索条目数 {legacy_count} 超过上限 {web_search_note_max}，本请求退化为 drop"
        ));
    }

    let mut rewritten: Vec<Value> = Vec::new();
    let push_sanitized = |rewritten: &mut Vec<Value>, report: &mut RewriteReport, item: Value| {
        if let Some((cleaned, count)) = strip_empty_text_parts(&item) {
            report.empty_parts_stripped += count;
            rewritten.push(cleaned);
        } else {
            rewritten.push(item);
        }
    };
    for item in items {
        if is_empty_text_message(item) {
            report.empty_messages_dropped += 1;
            continue;
        }
        if is_empty_reasoning(item) {
            report.empty_reasoning_dropped += 1;
            continue;
        }
        if let Some(stripped) =
            strip_unverifiable_encrypted_content_with_opaque(item, strip_encrypted_reasoning)
        {
            report.unverifiable_encrypted_content_stripped += 1;
            rewritten.push(stripped);
            continue;
        }
        if is_agent_message(item) {
            report.agent_messages_normalized += 1;
            push_sanitized(&mut rewritten, &mut report, agent_message_to_message(item));
            continue;
        }
        if is_orphan_injected_output(item) {
            report.orphan_outputs += 1;
            push_sanitized(
                &mut rewritten,
                &mut report,
                orphan_to_user_message(item, include_header),
            );
            continue;
        }
        if is_legacy_web_search(item) {
            match effective_mode.as_str() {
                "drop" => {
                    report.web_search_dropped += 1;
                    continue;
                }
                "normalize" => {
                    report.web_search_normalized += 1;
                    rewritten.extend(web_search_normalized_items(item));
                    continue;
                }
                _ => {
                    report.web_search_noted += 1;
                    rewritten.push(web_search_note_message(item));
                    continue;
                }
            }
        }
        push_sanitized(&mut rewritten, &mut report, item.clone());
    }
    let rewritten = normalize_empty_name_function_calls(&rewritten, &mut report);
    let rewritten = repair_tool_rounds(&rewritten, &mut report);
    (rewritten, report)
}
