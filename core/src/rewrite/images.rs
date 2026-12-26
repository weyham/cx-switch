//! 图片输出瘦身与多图工具结果 compat 策略。

use serde_json::{json, Value};

use super::RewriteReport;
use crate::config::ImageMultiToolMode;

/// 判定「超大体量图片条目」：`function_call_output` 的 `output` 数组含
/// `input_image`（base64 data URL）。`view_image` 工具的结果就是这种形态。
pub fn is_image_output(item: &Value) -> bool {
    if item.get("type").and_then(Value::as_str) != Some("function_call_output") {
        return false;
    }
    item.get("output")
        .and_then(Value::as_array)
        .is_some_and(|parts| {
            parts
                .iter()
                .any(|p| p.get("type").and_then(Value::as_str) == Some("input_image"))
        })
}

/// 把 `function_call_output` 中的 `input_image` 替换为占位文本。
pub fn slim_image_output(item: &Value) -> Value {
    let mut item = item.clone();
    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    if let Some(parts) = item.get_mut("output").and_then(Value::as_array_mut) {
        for part in parts.iter_mut() {
            if part.get("type").and_then(Value::as_str) == Some("input_image") {
                let url_len = part
                    .get("image_url")
                    .and_then(Value::as_str)
                    .map_or(0, |s| s.len());
                let mb = url_len as f64 / 1024.0 / 1024.0;
                *part = json!({
                    "type": "input_text",
                    "text": format!(
                        "[图片输出已省略：原始 base64 约 {mb:.1} MB，为通过上游体积限制已移除。调用：{call_id}]"
                    ),
                });
            }
        }
    }
    item
}

/// 请求体超限时，从最旧的图片条目开始替换为占位文本，保留最近 `keep_recent` 张。
///
/// 只处理 `function_call_output` 中的 `input_image`（`view_image` 工具结果）。
/// 用户主动贴入的 `message` 图片不受影响。
pub(super) fn slim_oversized_images(
    mut items: Vec<Value>,
    report: &mut RewriteReport,
    keep_recent: usize,
    threshold_bytes: usize,
) -> Vec<Value> {
    let img_indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, i)| is_image_output(i))
        .map(|(idx, _)| idx)
        .collect();
    if img_indices.len() <= keep_recent {
        return items;
    }
    // 有足够多的图片才可能触发，先算总大小
    let total_before: usize = items.iter().map(|i| i.to_string().len()).sum();
    if total_before <= threshold_bytes {
        return items;
    }
    let mut total = total_before;
    let replaceable = img_indices.len() - keep_recent;
    for &idx in img_indices.iter().take(replaceable) {
        if total <= threshold_bytes {
            break;
        }
        let old_size = items[idx].to_string().len();
        let new_item = slim_image_output(&items[idx]);
        let new_size = new_item.to_string().len();
        items[idx] = new_item;
        total = total - old_size + new_size;
        report.images_slimmed += 1;
    }
    if report.images_slimmed > 0 {
        report.notes.push(format!(
            "图片瘦身：替换 {} 张旧图片（保留最近 {keep_recent} 张），请求体约 {} MB → {} MB",
            report.images_slimmed,
            total_before / 1024 / 1024,
            total / 1024 / 1024
        ));
    }
    items
}

/// 按入口 `multi_image_tool_mode` 策略处理多张含图工具结果。
pub(super) fn apply_multi_image_tool_mode(
    items: Vec<Value>,
    mode: ImageMultiToolMode,
    report: &mut RewriteReport,
) -> Vec<Value> {
    if mode == ImageMultiToolMode::Passthrough {
        return items;
    }
    let image_tool_indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| is_image_output(item))
        .map(|(idx, _)| idx)
        .collect();
    // 兼容历史语义：只有当出现 2 个及以上含图输出（包括非工具结果）时才触发。
    let total_image_count = items
        .iter()
        .filter(|item| {
            item.get("output")
                .and_then(Value::as_array)
                .is_some_and(|parts| parts.iter().any(|part| part["type"] == "input_image"))
        })
        .count();
    if total_image_count <= 1 || image_tool_indices.is_empty() {
        return items;
    }

    let keep_idx = match mode {
        ImageMultiToolMode::TextifyAll => None,
        ImageMultiToolMode::KeepLatest => image_tool_indices.last().copied(),
        ImageMultiToolMode::Passthrough => unreachable!(),
    };

    let mut rewritten = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        if is_image_output(&item) && Some(idx) != keep_idx {
            rewritten.push(slim_image_output(&item));
            report.image_tool_results_text_only += 1;
        } else {
            rewritten.push(item);
        }
    }
    rewritten
}
