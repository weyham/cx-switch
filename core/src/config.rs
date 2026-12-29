//! 代理配置：监听地址与上游入口表（纯聚合模型 `hcy-<entry_key>/<real_model>`）。
//!
//! 配置文件位置按平台约定：Windows 为 exe 同目录 `config.json`（便携），
//! macOS 为 `~/Library/Application Support/Halcyon/config.json`（.app 内不可写），
//! 其他平台为 `~/.config/halcyon/config.json`。

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_CONFIG_NAME: &str = "config.json";
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8788";
pub const DEFAULT_WEB_SEARCH_MODE: &str = "note";
pub const DEFAULT_WEB_SEARCH_NOTE_MAX: usize = 20;
/// 聚合模型 ID 前缀：`hcy-<entry_key>/<real_model>`。
pub const AGGREGATED_PREFIX: &str = "hcy-";
/// Codex 侧 `experimental_bearer_token` 占位符；代理收到时绝不发往上游。
pub const PROXY_MANAGED_TOKEN: &str = "PROXY_MANAGED";
/// Codex 桌面版中 Halcyon 聚合提供商的固定标识。
pub const HALCYON_PROVIDER_ID: &str = "halcyon";

/// 配置文件内容指纹允许读取的最大字节数（防止异常超大文件撑爆内存）。
pub(crate) const MAX_CONFIG_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// 模型目录 / `models_cache` 等可选 JSON 文件允许读取的最大字节数。
pub(crate) const MAX_OPTIONAL_MODEL_JSON_BYTES: u64 = 32 * 1024 * 1024;

/// 有界读取文件全部字节；读取失败或超过 `max_bytes` 返回 `None`（fail closed，不返回截断内容）。
pub(crate) fn read_bounded_bytes(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    Some(bytes)
}

/// 可选文件有界读取：`Ok(None)` 仅表示文件确实不存在（NotFound）；
/// 超限、权限或其他 I/O 错误一律 `Err`，绝不把超限或读取失败误当“缺失”。
pub(crate) fn read_bounded_optional_bytes(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "optional file exceeds size limit",
        ));
    }
    Ok(Some(bytes))
}

/// 校验 `(provider, model)` 是否符合 Halcyon 聚合前缀约束：
/// - `provider == "halcyon"` 时，`model` 必须以 `hcy-` 开头；
/// - `provider != "halcyon"` 时，`model` 不得为 `hcy-*`；
/// - 任一为空或仅含空白时返回 `false`。
pub fn is_provider_model_compatible(provider: &str, model: &str) -> bool {
    let p = provider.trim();
    let m = model.trim();
    if p.is_empty() || m.is_empty() {
        return false;
    }
    if p == HALCYON_PROVIDER_ID {
        m.starts_with(AGGREGATED_PREFIX)
    } else {
        !m.starts_with(AGGREGATED_PREFIX)
    }
}

/// 判定跨提供商任务迁移与模型修复是否允许在 `(source, target)` 之间切换。
/// 允许任意非空且不同的源/目标提供商迁移（具体安全边界由迁移预检与写入守卫保障）。
pub fn is_supported_migration_pair(source: &str, target: &str) -> bool {
    let s = source.trim();
    let t = target.trim();
    !s.is_empty() && !t.is_empty() && s != t
}
/// 图片瘦身默认阈值（MB，base64 口径）：推荐 15 MB，超限才临时替换工具大图，
/// 对主流上游体积限制有充足余量（0 = 禁用）。
pub const DEFAULT_IMAGE_SLIM_THRESHOLD_MB: u64 = 15;
/// 图片瘦身默认保留最近 N 张。
pub const DEFAULT_IMAGE_SLIM_KEEP_RECENT: usize = 5;
pub const WEB_SEARCH_MODES: [&str; 3] = ["drop", "note", "normalize"];

/// 提供商兼容预设（驱动实时 compat 改写与用量模板默认识别的单一事实源）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Kimi,
    Glm,
    DeepSeek,
    #[default]
    Generic,
}

impl Preset {
    /// 根据上游 URL host 推断预设；不依赖路由名硬编码。
    pub fn from_upstream(upstream: &str) -> Self {
        match crate::balance::detect(upstream) {
            crate::balance::Provider::Kimi => Self::Kimi,
            crate::balance::Provider::Glm => Self::Glm,
            crate::balance::Provider::DeepSeek => Self::DeepSeek,
            crate::balance::Provider::Unknown => Self::Generic,
        }
    }

    /// 该预设默认的多图工具结果策略。
    pub fn default_multi_image_tool_mode(self) -> ImageMultiToolMode {
        match self {
            Self::Kimi => ImageMultiToolMode::TextifyAll,
            Self::Glm | Self::DeepSeek | Self::Generic => ImageMultiToolMode::Passthrough,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kimi => "kimi",
            Self::Glm => "glm",
            Self::DeepSeek => "deepseek",
            Self::Generic => "generic",
        }
    }
}

/// 多图片工具结果（`function_call_output` 内含 `input_image`）的兼容策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageMultiToolMode {
    /// 全部转成纯文本占位（Kimi 预设默认）。
    TextifyAll,
    /// 仅保留最近 1 条含图工具结果，其余转成纯文本占位。
    KeepLatest,
    /// 原样透传。
    #[default]
    Passthrough,
}

/// 单入口轻量 compat 覆盖项（未填项继承 `preset` 默认与全局默认）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompatOverrides {
    pub multi_image_tool_mode: Option<ImageMultiToolMode>,
    /// 单入口覆盖图片瘦身阈值（MB）；`Some(0)` 表示该入口禁用瘦身。
    pub image_slim_threshold_mb: Option<u64>,
    pub image_slim_keep_recent: Option<usize>,
    /// 是否剥离跨提供商无法验证的 opaque `encrypted_content`（默认保守关闭）。
    pub strip_encrypted_reasoning: Option<bool>,
    pub web_search: Option<String>,
    pub web_search_note_max: Option<usize>,
    pub orphan_header: Option<bool>,
}

/// 入口最终生效的 compat 配置（由全局默认 + `preset` 默认 + `CompatOverrides` 合并得出）。
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveCompat {
    pub web_search: String,
    pub web_search_note_max: usize,
    pub orphan_header: bool,
    pub image_slim_threshold_mb: u64,
    pub image_slim_keep_recent: usize,
    pub multi_image_tool_mode: ImageMultiToolMode,
    pub strip_encrypted_reasoning: bool,
}

impl Default for EffectiveCompat {
    fn default() -> Self {
        Self {
            web_search: DEFAULT_WEB_SEARCH_MODE.to_string(),
            web_search_note_max: DEFAULT_WEB_SEARCH_NOTE_MAX,
            orphan_header: true,
            image_slim_threshold_mb: DEFAULT_IMAGE_SLIM_THRESHOLD_MB,
            image_slim_keep_recent: DEFAULT_IMAGE_SLIM_KEEP_RECENT,
            multi_image_tool_mode: ImageMultiToolMode::Passthrough,
            strip_encrypted_reasoning: false,
        }
    }
}

impl EffectiveCompat {
    pub fn image_slim_threshold_bytes(&self) -> usize {
        if self.image_slim_threshold_mb == 0 {
            usize::MAX
        } else {
            (self.image_slim_threshold_mb as usize).saturating_mul(1024 * 1024)
        }
    }
}

/// 入口下登记的模型条目（用于 `hcy-<entry_key>/<real_model>` 聚合与 catalog 导出）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EntryModel {
    pub id: String,
    pub display_name: Option<String>,
    pub context_window: Option<u64>,
    pub default_reasoning_level: Option<String>,
    pub supported_reasoning_levels: Option<Vec<String>>,
    pub input_modalities: Option<Vec<String>>,
}

impl EntryModel {
    /// 生成面向桌面版模型选择器的区分显示名。
    pub fn display_label(&self, entry_display_name: &str) -> String {
        if let Some(custom) = self.display_name.as_deref().map(str::trim) {
            if !custom.is_empty() {
                return custom.to_string();
            }
        }
        format!("{}（{entry_display_name}）", self.id)
    }
}

/// 单入口 Key 池中的 Key 元数据（只含展示与调度元数据，绝不包含明文 secret）。
/// `deny_unknown_fields` 防止误把 `apiKey`/`secret` 等字段写进 `config.json`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EntryKeyMeta {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub priority: i64,
}

impl Default for EntryKeyMeta {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            enabled: true,
            priority: 0,
        }
    }
}

/// 校验 key_id 是否合法（ASCII 字母、数字、`-`、`_`，1..=64 字符；`default` 为旧单密钥默认槽位）。
pub fn is_valid_key_id(key_id: &str) -> bool {
    let t = key_id.trim();
    t == key_id
        && !t.is_empty()
        && t.len() <= 64
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 新版上游入口配置（`config.json` 的 `entries.<entry_key>`）。
/// API Key 不在此结构中存储，独立托管于 `secrets.json`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpstreamEntry {
    pub display_name: String,
    pub enabled: bool,
    pub preset: Option<Preset>,
    pub upstream: String,
    pub models: Vec<EntryModel>,
    pub compat: CompatOverrides,
    pub balance: Option<BalanceCfg>,
    /// 可选 Key 池元数据；缺省/空等价于单个 `default` Key，不自动迁移旧配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<EntryKeyMeta>>,
}

impl Default for UpstreamEntry {
    fn default() -> Self {
        Self {
            display_name: String::new(),
            enabled: true,
            preset: None,
            upstream: String::new(),
            models: Vec::new(),
            compat: CompatOverrides::default(),
            balance: None,
            keys: None,
        }
    }
}
/// 余额/额度查询覆盖配置（可选）：不写则按上游地址自动识别提供商。
/// `template`: deepseek / kimi / glm / custom / none（none 关闭该路由的查询）；
/// `url`: 查询地址覆盖（template=custom 时必填；其余场景不常用，提供商改地址时免发包）；
/// `custom`: template=custom 时的声明式解析规则（见 [`CustomSpec`]）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BalanceCfg {
    pub url: Option<String>,
    pub template: Option<String>,
    pub custom: Option<CustomSpec>,
}

/// 用量查询声明式规则：从提供商响应 JSON 提取结构化档位行（QuotaRow）。
/// 规则只接触**响应体**，永远不接触 Authorization 头。
///
/// 字段路径语法：`a.b[0].c`（`.` 分段、`[n]` 数组下标）；
/// `|` 分隔多个候选路径（取第一个命中），如 `nextResetTime|resetTime`；
/// 行内路径以 `/` 开头表示从**响应根**取值（默认相对当前条目）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomSpec {
    /// 行来源列表（合并取行；至少一个）。
    pub sources: Vec<RowSource>,
    /// pct 直读乘数（0-1 比例制填 100），默认 1。
    pub scale: Option<f64>,
    /// 档位名映射（原始值 → 显示名），作用于 label 解析结果。
    pub label_map: Option<BTreeMap<String, String>>,
    /// label 映射未命中时剥掉的前缀（如 "limit_"）。
    pub label_strip_prefix: Option<String>,
    /// detail 插值字段映射：占位路径 →（原始值 → 替换文本）。
    /// `"*"` 为通配项，替换文本里 `{raw}` 引用原值。
    pub field_map: Option<BTreeMap<String, BTreeMap<String, String>>>,
    /// 条件后缀：字段等于给定值时给 detail 追加后缀（如"（不可用）"）。
    pub flag_suffix: Vec<FlagSuffix>,
    /// 行排序：按首个命中的规则分组（稳定排序，未命中排最后）。
    pub sort: Vec<SortRule>,
}

/// 一个行来源：响应里的一个数组 / 映射 / 单对象。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RowSource {
    /// 行列表路径（相对响应根）；省略或 "." = 整个响应即一行；
    /// 指向对象且 rows_as != "map" 时视为单行。
    pub rows_path: Option<String>,
    /// "map"：目标对象是 键→条目 的映射（label 可用 "@key" 取键名）。
    pub rows_as: Option<String>,
    /// 行字段映射。
    pub row: RowSpec,
    /// 行过滤：字段值需在 one_of 列表中，否则丢弃该行。
    pub row_filter: Option<RowFilter>,
    /// map 模式下按条目键覆盖部分行字段（Some 字段生效）。
    pub row_overrides: Option<BTreeMap<String, RowSpec>>,
}

/// 行字段映射：值均为字段路径（label 另有两种特殊形态）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RowSpec {
    /// "@key"（map 条目键）/ "str:字面量" / 字段路径；缺省回退为条目键或 "额度"。
    pub label: Option<String>,
    /// 已用百分比直读路径（配合 scale）。
    pub pct: Option<String>,
    pub used: Option<String>,
    pub limit: Option<String>,
    pub remaining: Option<String>,
    /// 重置时间路径：epoch 毫秒（数字）或 ISO 字符串均可。
    pub reset: Option<String>,
    /// 插值模板，如 "¥{balance_infos[0].total_balance}"；
    /// `{path:默认}` 带缺省值；`{{` `}}` 转义字面花括号；
    /// 任一占位字段缺失且无缺省 → 整个 detail 丢弃（不字面输出）。
    pub detail: Option<String>,
}

/// 行过滤：path 字段（支持 `@key` 取 map 键名）的字符串值需在非空 one_of 中，且不在 none_of 中。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RowFilter {
    pub path: String,
    #[serde(default)]
    pub one_of: Vec<String>,
    /// 排除值列表：命中直接丢弃该行；省略或空数组时不做排除。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub none_of: Vec<String>,
}

/// 条件后缀：path 字段解析值 == equals 时给 detail 追加 suffix。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlagSuffix {
    pub path: String,
    pub equals: serde_json::Value,
    pub suffix: String,
}

/// 排序规则：四个匹配方式填一个（exact / prefix / suffix / contains）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SortRule {
    pub exact: Option<String>,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
    pub contains: Option<String>,
}

/// 一条已解析的上游入口 / 路由（`name` 即永久绑定的 `entry_key`）。
///
/// 仅通过聚合模型 `hcy-<entry_key>/<real_model>` 命中（走 `compat` + 托管 Key 替换 + fail closed）。
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub name: String,
    pub display_name: String,
    pub enabled: bool,
    pub preset: Preset,
    pub upstream: String,
    pub models: Vec<EntryModel>,
    pub web_search: String,
    pub web_search_note_max: usize,
    pub balance: Option<BalanceCfg>,
    pub compat: EffectiveCompat,
    /// Key 池元数据（空 = 旧单密钥 default 行为）。
    pub keys: Vec<EntryKeyMeta>,
    /// 是否显式配置过 keys（区分旧缺省与显式空数组）。
    pub keys_explicit: bool,
}

impl Route {
    pub fn has_model(&self, model_id: &str) -> bool {
        self.models.iter().any(|m| m.id == model_id)
    }
}

/// 构造聚合模型 ID：`hcy-<entry_key>/<real_model>`。
pub fn format_aggregated_model(entry_key: &str, real_model: &str) -> String {
    format!("{AGGREGATED_PREFIX}{entry_key}/{real_model}")
}

/// 收集当前所有已启用入口的聚合模型 ID（停用入口不并入）。
pub fn enabled_aggregated_model_ids(routes: &[Route]) -> Vec<String> {
    let mut out = Vec::new();
    for route in routes {
        if !route.enabled {
            continue;
        }
        for model in &route.models {
            let id = model.id.trim();
            if !id.is_empty() {
                out.push(format_aggregated_model(&route.name, id));
            }
        }
    }
    out
}

/// 校验 `entry_key` 是否合法（允许 ASCII 字母、数字、`-`、`_`，禁止 `/` / `:` / 空白）。
pub fn is_valid_entry_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 解析请求体 `model` 字段中的聚合模型 ID。
///
/// - 不以 `hcy-` 开头 → `None`（非聚合模型，走兼容逻辑）；
/// - 以 `hcy-` 开头但格式不合法 → `Some(Err(...))`（调用方必须 400 fail closed）；
/// - 合法 `hcy-<entry_key>/<real_model>` → `Some(Ok((entry_key, real_model)))`
///   （使用 `split_once('/')`，允许真实模型名本身包含 `/`）。
pub fn parse_aggregated_model(model: &str) -> Option<Result<(&str, &str), &'static str>> {
    let rest = model.strip_prefix(AGGREGATED_PREFIX)?;
    let Some((entry_key, real_model)) = rest.split_once('/') else {
        return Some(Err("聚合模型 ID 缺少 '/' 分隔符"));
    };
    if !is_valid_entry_key(entry_key) {
        return Some(Err("聚合模型 ID 中的入口 key 不合法"));
    }
    if real_model.trim().is_empty() {
        return Some(Err("聚合模型 ID 缺少真实模型名"));
    }
    Some(Ok((entry_key, real_model)))
}

/// 聚合路由解析失败原因（统一 fail closed，绝不回落其他入口）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AggregatedError {
    Malformed(&'static str),
    UnknownEntry(String),
    DisabledEntry(String),
    UnknownModel { entry: String, model: String },
}

impl AggregatedError {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::Malformed(_) => 400,
            Self::UnknownEntry(_) | Self::DisabledEntry(_) | Self::UnknownModel { .. } => 404,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "invalid_aggregated_model",
            Self::UnknownEntry(_) => "unknown_entry",
            Self::DisabledEntry(_) => "entry_disabled",
            Self::UnknownModel { .. } => "unknown_model",
        }
    }
}

impl fmt::Display for AggregatedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(msg) => f.write_str(msg),
            Self::UnknownEntry(key) => write!(f, "聚合入口不存在：{key}"),
            Self::DisabledEntry(key) => write!(f, "聚合入口已停用：{key}"),
            Self::UnknownModel { entry, model } => {
                write!(f, "入口 {entry} 未登记模型：{model}")
            }
        }
    }
}

impl std::error::Error for AggregatedError {}

/// 用量展示口径：已用百分比（`used`）或剩余百分比（`left`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageDisplay {
    #[default]
    Used,
    Left,
}

impl UsageDisplay {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Used => "used",
            Self::Left => "left",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "used" => Some(Self::Used),
            "left" => Some(Self::Left),
            _ => None,
        }
    }
}

/// 配置文件。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub listen: String,
    pub log_level: String,
    pub log_file: String,
    /// 上游入口表（`entries.<entry_key>`）。
    pub entries: BTreeMap<String, UpstreamEntry>,
    /// 上游入口显示与聚合输出顺序（未列出的 key 按字母序附在末尾；去重、忽略不存在的 key）。
    #[serde(default)]
    pub entry_order: Vec<String>,
    /// 已停用/删除且永久禁止复用的入口 key 列表（避免旧会话串 Key）。
    pub retired_entry_keys: Vec<String>,
    pub orphan_header: bool,
    /// 请求体超过该阈值（MB）时触发图片瘦身。0 = 禁用。
    pub image_slim_threshold_mb: u64,
    /// 图片瘦身时保留最近 N 张不替换。
    pub image_slim_keep_recent: usize,
    /// 全局用量展示口径（缺省 `used`，兼容旧版配置）。
    #[serde(default)]
    pub usage_display: UsageDisplay,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: DEFAULT_LISTEN.to_string(),
            log_level: "info".to_string(),
            log_file: String::new(),
            entries: BTreeMap::new(),
            entry_order: Vec::new(),
            retired_entry_keys: Vec::new(),
            orphan_header: true,
            image_slim_threshold_mb: DEFAULT_IMAGE_SLIM_THRESHOLD_MB,
            image_slim_keep_recent: DEFAULT_IMAGE_SLIM_KEEP_RECENT,
            usage_display: UsageDisplay::default(),
        }
    }
}

/// 校验后的运行配置。
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub listen: String,
    pub log_level: String,
    pub log_file: String,
    pub routes: Vec<Route>,
    pub orphan_header: bool,
    /// 请求体超过该阈值（MB）时触发图片瘦身。0 = 禁用。
    pub image_slim_threshold_mb: u64,
    /// 图片瘦身时保留最近 N 张不替换。
    pub image_slim_keep_recent: usize,
    /// 全局用量展示口径。
    pub usage_display: UsageDisplay,
}

impl ResolvedConfig {
    /// 图片瘦身阈值（字节）。
    pub fn image_slim_threshold_bytes(&self) -> usize {
        (self.image_slim_threshold_mb as usize) * 1024 * 1024
    }
}

impl ResolvedConfig {
    pub fn route_by_name(&self, name: &str) -> Option<&Route> {
        if name.is_empty() {
            return None;
        }
        self.routes.iter().find(|r| r.name == name)
    }

    /// 精确解析聚合模型目标入口；任何异常一律 fail closed 返回 Err，绝不回落。
    pub fn resolve_aggregated(
        &self,
        entry_key: &str,
        real_model: &str,
    ) -> Result<&Route, AggregatedError> {
        let route = self
            .route_by_name(entry_key)
            .ok_or_else(|| AggregatedError::UnknownEntry(entry_key.to_string()))?;
        if !route.enabled {
            return Err(AggregatedError::DisabledEntry(entry_key.to_string()));
        }
        if !route.has_model(real_model) {
            return Err(AggregatedError::UnknownModel {
                entry: entry_key.to_string(),
                model: real_model.to_string(),
            });
        }
        Ok(route)
    }
}

/// 配置不合法。
#[derive(Debug)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

fn resolve_one_entry(
    key: &str,
    entry: &UpstreamEntry,
    data: &Config,
    retired: &[String],
    check_retired: bool,
) -> Result<Route, ConfigError> {
    if !is_valid_entry_key(key) {
        return Err(ConfigError(format!(
            "入口 key 不合法（仅支持 ASCII 字母、数字、-、_）：{key}"
        )));
    }
    if check_retired && retired.iter().any(|r| r == key) {
        return Err(ConfigError(format!(
            "入口 key '{key}' 已退役，禁止复用（避免旧会话串 Key）"
        )));
    }
    if entry.upstream.is_empty() {
        return Err(ConfigError(format!("入口 {key} 缺少 upstream")));
    }
    let upstream = entry.upstream.trim_end_matches('/').to_string();
    if !(upstream.starts_with("http://") || upstream.starts_with("https://")) {
        return Err(ConfigError(format!(
            "入口 {key} 的 upstream 必须是 http(s) URL"
        )));
    }
    let preset = entry
        .preset
        .unwrap_or_else(|| Preset::from_upstream(&upstream));
    let web_search = entry
        .compat
        .web_search
        .clone()
        .unwrap_or_else(|| DEFAULT_WEB_SEARCH_MODE.to_string());
    if !WEB_SEARCH_MODES.contains(&web_search.as_str()) {
        return Err(ConfigError(format!(
            "入口 {key} 的 web_search 只能是 {}",
            WEB_SEARCH_MODES.join(" / ")
        )));
    }
    let mut seen_models = std::collections::BTreeSet::new();
    let mut models = Vec::with_capacity(entry.models.len());
    for model in &entry.models {
        let id = model.id.trim().to_string();
        if id.is_empty() {
            return Err(ConfigError(format!("入口 {key} 存在空模型 id")));
        }
        if !seen_models.insert(id.clone()) {
            return Err(ConfigError(format!("入口 {key} 存在重复模型 id：{id}")));
        }
        let mut normalized = model.clone();
        normalized.id = id.clone();
        if let Some(levels) = model.supported_reasoning_levels.as_ref() {
            let unknown = crate::reasoning::unknown_reasoning_levels(levels);
            if !unknown.is_empty() {
                return Err(ConfigError(format!(
                    "入口 {key} 的模型 {id} 含未知推理档位：{}",
                    unknown.join("、")
                )));
            }
            // 规范化排序去空；`persistent` 仅保留在配置中不供选择；空选择归一为 None（继承默认）。
            let mut canonical = crate::reasoning::canonical_reasoning_levels(levels);
            if levels
                .iter()
                .any(|l| l.trim().eq_ignore_ascii_case("persistent"))
            {
                canonical.push("persistent".to_string());
            }
            normalized.supported_reasoning_levels = if canonical.is_empty() {
                None
            } else {
                Some(canonical)
            };
        }
        if let Some(default) = model.default_reasoning_level.as_deref() {
            let normalized_default = default.trim().to_ascii_lowercase();
            if !normalized_default.is_empty() {
                if !crate::reasoning::is_reasoning_level(&normalized_default) {
                    return Err(ConfigError(format!(
                        "入口 {key} 的模型 {id} 含未知默认推理档位：{normalized_default}"
                    )));
                }
                normalized.default_reasoning_level = Some(normalized_default);
            } else {
                normalized.default_reasoning_level = None;
            }
        }
        models.push(normalized);
    }
    if let Some(b) = &entry.balance {
        if b.template.as_deref() == Some("custom") {
            if b.url.as_deref().map(str::trim).unwrap_or("").is_empty() {
                return Err(ConfigError(format!(
                    "入口 {key} 的 balance template=custom 需要 url"
                )));
            }
            let spec = b.custom.as_ref().ok_or_else(|| {
                ConfigError(format!(
                    "入口 {key} 的 balance template=custom 缺少 custom 规则"
                ))
            })?;
            crate::balance::validate_custom(spec)
                .map_err(|e| ConfigError(format!("入口 {key} 的 custom 规则不合法：{e}")))?;
        }
    }
    let web_search_note_max = entry
        .compat
        .web_search_note_max
        .unwrap_or(DEFAULT_WEB_SEARCH_NOTE_MAX);
    let compat = EffectiveCompat {
        web_search: web_search.clone(),
        web_search_note_max,
        orphan_header: entry.compat.orphan_header.unwrap_or(data.orphan_header),
        image_slim_threshold_mb: entry
            .compat
            .image_slim_threshold_mb
            .unwrap_or(data.image_slim_threshold_mb),
        image_slim_keep_recent: entry
            .compat
            .image_slim_keep_recent
            .unwrap_or(data.image_slim_keep_recent),
        multi_image_tool_mode: entry
            .compat
            .multi_image_tool_mode
            .unwrap_or_else(|| preset.default_multi_image_tool_mode()),
        strip_encrypted_reasoning: entry.compat.strip_encrypted_reasoning.unwrap_or(false),
    };
    let display_name = if entry.display_name.trim().is_empty() {
        key.to_string()
    } else {
        entry.display_name.trim().to_string()
    };
    let keys_explicit = entry.keys.is_some();
    let mut keys_meta: Vec<EntryKeyMeta> =
        Vec::with_capacity(entry.keys.as_deref().map_or(0, |v| v.len()));
    let mut seen_key_ids = std::collections::BTreeSet::new();
    for km in entry.keys.as_deref().unwrap_or(&[]) {
        if !is_valid_key_id(km.id.trim()) {
            return Err(ConfigError(format!("入口 {key} 的 keys 含非法 Key id")));
        }
        let kid = km.id.trim().to_string();
        if !seen_key_ids.insert(kid.clone()) {
            return Err(ConfigError(format!("入口 {key} 的 keys 存在重复 Key id")));
        }
        let label = if km.label.trim().is_empty() {
            if kid == "default" {
                "默认 Key".to_string()
            } else {
                kid.clone()
            }
        } else {
            km.label.trim().chars().take(64).collect()
        };
        keys_meta.push(EntryKeyMeta {
            id: kid,
            label,
            enabled: km.enabled,
            priority: km.priority,
        });
    }
    Ok(Route {
        name: key.to_string(),
        display_name,
        enabled: entry.enabled,
        preset,
        upstream,
        models,
        web_search,
        web_search_note_max,
        balance: entry.balance.clone(),
        compat,
        keys: keys_meta,
        keys_explicit,
    })
}

/// 规范化入口顺序：保留 `order` 中首次出现的有效 key（存在于 `entries`），
/// 再将未列出的 key 按 `BTreeMap` 字母序追加到末尾。
pub fn normalize_entry_order(
    order: &[String],
    entries: &BTreeMap<String, UpstreamEntry>,
) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut ordered = Vec::with_capacity(entries.len());
    for raw in order {
        let key = raw.trim();
        if !key.is_empty() && entries.contains_key(key) && seen.insert(key.to_string()) {
            ordered.push(key.to_string());
        }
    }
    for key in entries.keys() {
        if seen.insert(key.clone()) {
            ordered.push(key.clone());
        }
    }
    ordered
}

impl TryFrom<Config> for ResolvedConfig {
    type Error = ConfigError;

    fn try_from(data: Config) -> Result<Self, ConfigError> {
        let ordered_keys = normalize_entry_order(&data.entry_order, &data.entries);
        let mut routes = Vec::with_capacity(ordered_keys.len());
        for key in ordered_keys {
            let entry = &data.entries[&key];
            routes.push(resolve_one_entry(
                &key,
                entry,
                &data,
                &data.retired_entry_keys,
                true,
            )?);
        }
        if !data.listen.contains(':') {
            return Err(ConfigError("listen 需形如 127.0.0.1:8788".to_string()));
        }
        Ok(ResolvedConfig {
            listen: data.listen,
            log_level: data.log_level,
            log_file: data.log_file,
            routes,
            orphan_header: data.orphan_header,
            image_slim_threshold_mb: data.image_slim_threshold_mb,
            image_slim_keep_recent: data.image_slim_keep_recent,
            usage_display: data.usage_display,
        })
    }
}

/// 读取 JSON 配置。
pub fn load_json(path: &Path) -> Result<Config, ConfigError> {
    let raw = std::fs::read(path)
        .map_err(|e| ConfigError(format!("读取配置失败：{}: {e}", path.display())))?;
    serde_json::from_slice(&raw)
        .map_err(|e| ConfigError(format!("配置文件不是合法 JSON：{}: {e}", path.display())))
}

/// 配置文件路径（按平台约定，见模块注释）。
pub fn default_config_path() -> PathBuf {
    crate::data_dir::resolve(
        crate::data_dir::parse_cli_data_dir(&std::env::args().collect::<Vec<_>>()).as_deref(),
    )
    .path
    .join(DEFAULT_CONFIG_NAME)
}

/// 默认配置查找：只读 [`default_config_path`]（平台约定位置）。
/// 返回 (配置, 来源描述)。没有则给内置默认（空路由表）。
pub fn load_default() -> (Config, String) {
    let path = default_config_path();
    if path.exists() {
        match load_json(&path) {
            Ok(c) => return (c, path.display().to_string()),
            Err(e) => log::warn!("{e}，使用内置默认配置"),
        }
    }
    (Config::default(), "内置默认（未找到配置文件）".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_aggregated_model_ids() {
        assert_eq!(parse_aggregated_model("kimi-k3"), None);
        assert_eq!(
            parse_aggregated_model("hcy-kimi1/kimi-k3"),
            Some(Ok(("kimi1", "kimi-k3")))
        );
        assert_eq!(
            parse_aggregated_model("hcy-relay_1/vendor/model-v2"),
            Some(Ok(("relay_1", "vendor/model-v2")))
        );
        assert!(parse_aggregated_model("hcy-kimi1").unwrap().is_err());
        assert!(parse_aggregated_model("hcy-/kimi-k3").unwrap().is_err());
        assert!(parse_aggregated_model("hcy-kimi1/").unwrap().is_err());
        assert!(parse_aggregated_model("hcy-bad key/m").unwrap().is_err());
    }

    #[test]
    fn entries_override_compat_and_reject_retired_or_duplicate_models() {
        let mut entries = BTreeMap::new();
        entries.insert(
            "kimi-alt".to_string(),
            UpstreamEntry {
                display_name: "Kimi 备用".to_string(),
                enabled: true,
                preset: Some(Preset::Kimi),
                upstream: "https://relay.example.invalid/v1".to_string(),
                models: vec![EntryModel {
                    id: "kimi-k3".to_string(),
                    ..Default::default()
                }],
                compat: CompatOverrides {
                    multi_image_tool_mode: Some(ImageMultiToolMode::KeepLatest),
                    image_slim_threshold_mb: Some(12),
                    image_slim_keep_recent: Some(2),
                    strip_encrypted_reasoning: Some(true),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let cfg = Config {
            entries: entries.clone(),
            ..Default::default()
        };
        let resolved = ResolvedConfig::try_from(cfg).unwrap();
        let r = resolved.resolve_aggregated("kimi-alt", "kimi-k3").unwrap();
        assert_eq!(r.preset, Preset::Kimi);
        assert_eq!(
            r.compat.multi_image_tool_mode,
            ImageMultiToolMode::KeepLatest
        );
        assert_eq!(r.compat.image_slim_threshold_bytes(), 12 * 1024 * 1024);
        assert_eq!(r.compat.image_slim_keep_recent, 2);
        assert!(r.compat.strip_encrypted_reasoning);
        assert_eq!(
            r.models[0].display_label(&r.display_name),
            "kimi-k3（Kimi 备用）"
        );
        assert!(matches!(
            resolved.resolve_aggregated("kimi-alt", "other"),
            Err(AggregatedError::UnknownModel { .. })
        ));
        assert!(matches!(
            resolved.resolve_aggregated("missing", "kimi-k3"),
            Err(AggregatedError::UnknownEntry(_))
        ));

        let retired_cfg = Config {
            entries: entries.clone(),
            retired_entry_keys: vec!["kimi-alt".to_string()],
            ..Default::default()
        };
        assert!(ResolvedConfig::try_from(retired_cfg).is_err());

        let mut dup_entries = entries;
        dup_entries
            .get_mut("kimi-alt")
            .unwrap()
            .models
            .push(EntryModel {
                id: "kimi-k3".to_string(),
                ..Default::default()
            });
        assert!(ResolvedConfig::try_from(Config {
            entries: dup_entries,
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn migration_pair_allows_expected_transitions_and_rejects_others() {
        for (src, dst) in [
            ("openai", "halcyon"),
            ("halcyon", "openai"),
            ("custom", "halcyon"),
            ("halcyon", "custom"),
            ("openai", "custom"),
            ("custom-a", "custom-b"),
            ("unknown", "halcyon"),
        ] {
            assert!(
                is_supported_migration_pair(src, dst),
                "expected {src} -> {dst} to be supported"
            );
        }
        for (src, dst) in [
            ("custom", "custom"),
            ("halcyon", "halcyon"),
            ("openai", "openai"),
            ("", "halcyon"),
            ("halcyon", ""),
            ("   ", "openai"),
            ("openai", "   "),
            ("", ""),
        ] {
            assert!(
                !is_supported_migration_pair(src, dst),
                "expected {src} -> {dst} to be rejected"
            );
        }
    }

    #[test]
    fn entry_order_controls_routes_and_dedups_unknown_keys() {
        let mut entries = BTreeMap::new();
        for (k, url) in [
            ("a", "https://a.example.invalid"),
            ("m", "https://m.example.invalid"),
            ("z", "https://z.example.invalid"),
        ] {
            entries.insert(
                k.to_string(),
                UpstreamEntry {
                    upstream: url.to_string(),
                    ..Default::default()
                },
            );
        }
        let ordered = ResolvedConfig::try_from(Config {
            entries: entries.clone(),
            entry_order: vec![
                "z".to_string(),
                "missing".to_string(),
                "a".to_string(),
                "z".to_string(),
                "".to_string(),
            ],
            ..Default::default()
        })
        .unwrap();
        let names: Vec<&str> = ordered.routes.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["z", "a", "m"]);

        let normalized = normalize_entry_order(
            &[
                "z".to_string(),
                "missing".to_string(),
                "z".to_string(),
                "a".to_string(),
            ],
            &entries,
        );
        assert_eq!(normalized, vec!["z", "a", "m"]);

        let fallback = ResolvedConfig::try_from(Config {
            entries,
            entry_order: Vec::new(),
            ..Default::default()
        })
        .unwrap();
        let fallback_names: Vec<&str> = fallback.routes.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(fallback_names, vec!["a", "m", "z"]);
    }

    #[test]
    fn provider_model_compatibility_enforces_hcy_prefix() {
        assert!(is_provider_model_compatible("openai", "gpt-5"));
        assert!(is_provider_model_compatible("openai", "gpt-6.3-astra"));
        assert!(!is_provider_model_compatible("openai", "hcy-entry/model-a"));
        assert!(is_provider_model_compatible("halcyon", "hcy-entry/model-a"));
        assert!(!is_provider_model_compatible("halcyon", "gpt-5"));
        assert!(is_provider_model_compatible("custom", "k3.1-pro"));
        assert!(!is_provider_model_compatible("custom", "hcy-entry/model-a"));
        assert!(!is_provider_model_compatible("", "gpt-5"));
        assert!(!is_provider_model_compatible("   ", "gpt-5"));
        assert!(!is_provider_model_compatible("openai", ""));
        assert!(!is_provider_model_compatible("halcyon", "   "));
    }

    #[test]
    fn usage_display_defaults_to_used_and_round_trips() {
        let old: Config = serde_json::from_str(r#"{"listen":"127.0.0.1:8788"}"#).unwrap();
        assert_eq!(old.usage_display, UsageDisplay::Used);
        assert_eq!(old.usage_display.as_str(), "used");
        assert_eq!(UsageDisplay::parse("used"), Some(UsageDisplay::Used));
        assert_eq!(UsageDisplay::parse(" LEFT "), Some(UsageDisplay::Left));
        assert_eq!(UsageDisplay::parse("invalid"), None);

        let left_cfg = Config {
            usage_display: UsageDisplay::Left,
            ..Default::default()
        };
        let encoded = serde_json::to_string(&left_cfg).unwrap();
        assert!(encoded.contains(r#""usage_display":"left""#), "{encoded}");
        let decoded: Config = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.usage_display, UsageDisplay::Left);
        let resolved = ResolvedConfig::try_from(decoded).unwrap();
        assert_eq!(resolved.usage_display, UsageDisplay::Left);
    }

    #[test]
    fn entry_keys_metadata_no_secret_no_auto_migration_and_kimi2_independent() {
        // 旧入口 JSON 无 keys -> 解析后序列化仍不输出 keys 字段（不自动迁移写盘结构）。
        let old: UpstreamEntry = serde_json::from_str(
            r#"{"display_name":"K","upstream":"https://api.kimi.com/coding/v1","models":[{"id":"m"}]}"#,
        )
        .unwrap();
        assert!(old.keys.is_none());
        assert!(serde_json::to_value(&old).unwrap().get("keys").is_none());

        // keys 元数据里夹带 apiKey 明文 -> 反序列化直接拒绝，绝不写进 config.json。
        let evil = serde_json::json!({
            "id": "k2", "label": "备用", "apiKey": "sk-should-never-be-in-config"
        });
        assert!(serde_json::from_value::<EntryKeyMeta>(evil).is_err());
        let mut entry_with_secret = serde_json::to_value(&old).unwrap();
        entry_with_secret["keys"] = serde_json::json!([
            {"id": "k2", "label": "备用", "secret": "sk-leak"}
        ]);
        assert!(serde_json::from_value::<UpstreamEntry>(entry_with_secret).is_err());

        // 正常 keys 元数据 + kimi2 独立入口互不合并/改名。
        let mut entries = BTreeMap::new();
        entries.insert(
            "kimi".to_string(),
            UpstreamEntry {
                upstream: "https://api.kimi.com/coding/v1".to_string(),
                models: vec![EntryModel {
                    id: "m".to_string(),
                    ..Default::default()
                }],
                keys: Some(vec![
                    EntryKeyMeta {
                        id: "default".to_string(),
                        label: "默认 Key".to_string(),
                        enabled: true,
                        priority: 0,
                    },
                    EntryKeyMeta {
                        id: "k2".to_string(),
                        label: "第二把".to_string(),
                        enabled: false,
                        priority: 5,
                    },
                ]),
                ..Default::default()
            },
        );
        entries.insert(
            "kimi2".to_string(),
            UpstreamEntry {
                upstream: "https://api.kimi.com/coding/v1".to_string(),
                models: vec![EntryModel {
                    id: "m".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let resolved = ResolvedConfig::try_from(Config {
            entries: entries.clone(),
            ..Default::default()
        })
        .unwrap();
        let r1 = resolved.resolve_aggregated("kimi", "m").unwrap();
        let r2 = resolved.resolve_aggregated("kimi2", "m").unwrap();
        assert_eq!(r1.name, "kimi");
        assert_eq!(r1.keys.len(), 2);
        assert!(!r1.keys[1].enabled && r1.keys[1].priority == 5);
        assert_eq!(r2.name, "kimi2");
        assert!(r2.keys.is_empty() && !r2.keys_explicit);
        assert!(r1.keys_explicit);

        // 非法/重复 key id 拒绝。
        for bad_keys in [
            vec![EntryKeyMeta {
                id: "a b".to_string(),
                ..Default::default()
            }],
            vec![
                EntryKeyMeta {
                    id: "dup".to_string(),
                    ..Default::default()
                },
                EntryKeyMeta {
                    id: "dup".to_string(),
                    ..Default::default()
                },
            ],
        ] {
            let mut e2 = entries.clone();
            e2.get_mut("kimi").unwrap().keys = Some(bad_keys);
            assert!(ResolvedConfig::try_from(Config {
                entries: e2,
                ..Default::default()
            })
            .is_err());
        }
    }

    #[test]
    fn bounded_reads_handle_equal_length_missing_and_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut prev = None;
        for i in 0..64 {
            let content = if i % 2 == 0 {
                b"model_provider='alpha'\n".as_slice()
            } else {
                b"model_provider='bravo'\n".as_slice()
            };
            std::fs::write(&path, content).unwrap();
            let read = read_bounded_bytes(&path, MAX_CONFIG_FILE_BYTES).unwrap();
            if let Some(p) = prev.take() {
                assert_ne!(read, p, "等长快速交替写入必须读到最新内容");
            }
            assert_eq!(read, content);
            prev = Some(read);
        }

        assert!(
            read_bounded_bytes(&dir.path().join("missing.toml"), MAX_CONFIG_FILE_BYTES).is_none()
        );
        let missing_opt = dir.path().join("missing.toml");
        assert_eq!(
            read_bounded_optional_bytes(&missing_opt, MAX_CONFIG_FILE_BYTES).unwrap(),
            None,
            "可选文件确实不存在时必须 Ok(None)"
        );
        std::fs::write(&path, b"123456789").unwrap();
        assert!(read_bounded_bytes(&path, 8).is_none());
        assert!(
            read_bounded_optional_bytes(&path, 8).is_err(),
            "可选文件超限必须 Err，绝不能返回 Ok(None) 冒充缺失"
        );
    }
}
