//! 预设化兼容改写选项（与 `config::EffectiveCompat` 对齐）。

use crate::config::{
    EffectiveCompat, ImageMultiToolMode, DEFAULT_IMAGE_SLIM_KEEP_RECENT,
    DEFAULT_IMAGE_SLIM_THRESHOLD_MB, DEFAULT_WEB_SEARCH_MODE, DEFAULT_WEB_SEARCH_NOTE_MAX,
};

/// 单次请求出口改写的完整参数集合。
#[derive(Debug, Clone)]
pub struct RewriteOptions {
    pub web_search: String,
    pub web_search_note_max: usize,
    pub include_header: bool,
    pub image_slim_threshold_bytes: usize,
    pub image_slim_keep_recent: usize,
    pub multi_image_tool_mode: ImageMultiToolMode,
    /// 是否额外剥离带有可读明文的 opaque `encrypted_content`（默认保守关闭）。
    pub strip_encrypted_reasoning: bool,
    /// 入站 HTTP 原始请求体字节数（用于 `slim_oversized_images` 未超限时的 O(1) 短路）。
    pub raw_body_bytes: Option<usize>,
}

impl Default for RewriteOptions {
    fn default() -> Self {
        Self {
            web_search: DEFAULT_WEB_SEARCH_MODE.to_string(),
            web_search_note_max: DEFAULT_WEB_SEARCH_NOTE_MAX,
            include_header: true,
            image_slim_threshold_bytes: (DEFAULT_IMAGE_SLIM_THRESHOLD_MB as usize) * 1024 * 1024,
            image_slim_keep_recent: DEFAULT_IMAGE_SLIM_KEEP_RECENT,
            multi_image_tool_mode: ImageMultiToolMode::Passthrough,
            strip_encrypted_reasoning: false,
            raw_body_bytes: None,
        }
    }
}

impl From<&EffectiveCompat> for RewriteOptions {
    fn from(compat: &EffectiveCompat) -> Self {
        Self {
            web_search: compat.web_search.clone(),
            web_search_note_max: compat.web_search_note_max,
            include_header: compat.orphan_header,
            image_slim_threshold_bytes: compat.image_slim_threshold_bytes(),
            image_slim_keep_recent: compat.image_slim_keep_recent,
            multi_image_tool_mode: compat.multi_image_tool_mode,
            strip_encrypted_reasoning: compat.strip_encrypted_reasoning,
            raw_body_bytes: None,
        }
    }
}
