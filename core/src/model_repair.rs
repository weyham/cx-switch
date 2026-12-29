//! 只读诊断线程的模型与提供商是否匹配。
//!
//! 扫描全量 `~/.codex/sessions\**\*.jsonl`，按 thread 聚合（同 thread 多分片
//! 合并到同一 task 的 files）。以状态库指向的活动分片为准，缺失时回退到
//! 修改时间最新的分片。提供商冲突独立于模型目录，不能通过 resume 切换。

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{json, Value};

/// 自动审查（Guardian review）线程的 `thread_source` 标记：不进入普通修复结果。
pub const GUARDIAN_REVIEW_SOURCE: &str = "guardian_review";

/// 判断 rollout 的 session_meta 是否属于 Codex 自动审查线程。
///
/// 状态库不是唯一信息源：新创建或尚未迁移的线程可能只把来源写在
/// `session_meta` 中，因此同时识别 `thread_source` 与 `source.subagent.other`。
pub fn is_guardian_review_payload(payload: &Value) -> bool {
    payload.get("thread_source").and_then(Value::as_str) == Some(GUARDIAN_REVIEW_SOURCE)
        || payload
            .pointer("/source/subagent/other")
            .and_then(Value::as_str)
            == Some("guardian")
}

use crate::rewrite::ModelInfo;

/// 一个文件的扫描/修复结果。
#[derive(Debug, Clone)]
pub struct FileModelReport {
    pub path: PathBuf,
    /// 发现的字段路径（如 `thread_settings.model`、`session_meta.provenance.model`）。
    pub fields: Vec<String>,
    /// 修复后实际改了哪些字段。
    pub changed_fields: Vec<String>,
    /// 修复后的备份路径。
    pub backup_path: Option<PathBuf>,
    /// 文件内时间戳不可解析的 thread_settings_applied 记录数。
    pub unparseable_authority: usize,
    /// 读取/解析错误。
    pub error: Option<String>,
}

/// 一个 thread 的聚合报告。
#[derive(Debug, Clone)]
pub struct TaskModelReport {
    pub thread_id: String,
    /// 任务名（侧边栏标题 → 首条用户消息 → 前端回退短 id）。
    pub title: Option<String>,
    /// 项目名：分片 session_meta.cwd 的目录名。
    pub project: Option<String>,
    /// 线程来源（state DB `thread_source`，如 `guardian_review`）。
    pub thread_source: Option<String>,
    /// 任务 provider 未登记（不存在）或配置不可用（失效）时的 provider 标识。
    pub provider_mismatch: Option<String>,
    /// 模型在任务 provider 下不可用或前缀不兼容（模型失效）。
    pub model_mismatch: Option<String>,
    /// `"missing"`（提供商不存在）/ `"unavailable"`（提供商失效）；合法时为 `None`。
    pub provider_issue_kind: Option<String>,
    pub can_migrate: bool,
    /// 是否属于已归档任务（只读诊断，禁止自动修复或迁移）。
    pub archived: bool,
    /// 活动分片的当前模型，缺失时为空字符串。
    pub current_model: String,
    pub target_model: String,
    pub mismatch_count: usize,
    /// 时间戳不可解析的权威记录总数（各分片合计）。
    pub unparseable_authority: usize,
    pub files: Vec<FileModelReport>,
}

impl TaskModelReport {
    pub fn to_json(&self) -> Value {
        json!({
            "thread_id": self.thread_id,
            "title": self.title,
            "project": self.project,
            "thread_source": self.thread_source,
            "provider_mismatch": self.provider_mismatch,
            "model_mismatch": self.model_mismatch,
            "provider_issue_kind": self.provider_issue_kind,
            "can_migrate": self.can_migrate,
            "archived": self.archived,
            "current_model": self.current_model,
            "target_model": self.target_model,
            "mismatch_count": self.mismatch_count,
            "unparseable_authority": self.unparseable_authority,
            "error": Value::Null,
            "files": self.files.iter().map(|f| json!({
                "path": f.path.to_string_lossy(),
                "fields": f.fields,
                "changed_fields": f.changed_fields,
                "backup_path": f.backup_path.as_ref().map(|b| b.to_string_lossy()),
                "unparseable_authority": f.unparseable_authority,
                "error": f.error,
            })).collect::<Vec<_>>(),
        })
    }
}

/// 单个已扫描文件的最小信息。
#[derive(Debug, Clone)]
struct ScannedFile {
    path: PathBuf,
    /// 状态库无法定位活动分片时使用的修改时间。
    modified: Option<SystemTime>,
    fields: Vec<(String, String)>,
    authority: RolloutAuthority,
    /// 本文件最后一条 turn_context 的模型（权威记录缺失时的回退：
    /// Codex resume 实际使用每轮持久化的模型绑定）。
    last_turn_context_model: Option<String>,
}

/// 扫描期间按 thread 聚合的中间结果。
#[derive(Debug, Default)]
struct ScannedThread {
    guardian: bool,
    in_archived_dir: bool,
    project: Option<String>,
    first_user_message: Option<String>,
    files: Vec<ScannedFile>,
}

/// 从 JSONL record 中提取 thread id。
///
/// 真实 rollout 的第一行 `session_meta` 把 id 放在 payload 根部；
/// 后续 `event_msg` 则通过 `thread_id` 引用同一任务（没有嵌套层）。
fn extract_thread_id(payload: &Value) -> Option<&str> {
    payload
        .pointer("/id")
        .or_else(|| payload.pointer("/session_id"))
        .or_else(|| payload.pointer("/thread_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

/// 从 JSONL 的 payload 中提取模型相关字段路径和当前值。
fn extract_model_fields(record: &Value, payload: &Value) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    let record_type = record.get("type").and_then(Value::as_str);

    // thread_settings.model
    if let Some(model) = payload
        .pointer("/thread_settings/model")
        .and_then(Value::as_str)
    {
        fields.push(("thread_settings.model".to_string(), model.to_string()));
    }

    // world_state 是 Codex 恢复任务设置的主来源，同时存在直接 model 与
    // settings.model 两种真实形态。
    if record_type == Some("world_state") {
        for (path, label) in [
            (
                "/state/collaboration_mode/model",
                "world_state.state.collaboration_mode.model",
            ),
            (
                "/state/collaboration_mode/settings/model",
                "world_state.state.collaboration_mode.settings.model",
            ),
        ] {
            if let Some(model) = payload.pointer(path).and_then(Value::as_str) {
                fields.push((label.to_string(), model.to_string()));
            }
        }
    }

    // turn_context 的 payload.model 是每轮请求的持久化模型绑定。
    if record_type == Some("turn_context") {
        if let Some(model) = payload.pointer("/model").and_then(Value::as_str) {
            fields.push(("turn_context.payload.model".to_string(), model.to_string()));
        }
    }

    // 只在 session_meta 行提取 provenance.model；event_msg 中不存在这个字段。
    // payload.model_provider 单独判定，不能拿它和可用模型目录比较。
    if record_type == Some("session_meta") {
        if let Some(model) = payload
            .pointer("/base_instructions/provenance/model")
            .and_then(Value::as_str)
        {
            fields.push((
                "session_meta.base_instructions.provenance.model".to_string(),
                model.to_string(),
            ));
        }
    }
    fields
}

/// 仅已知且不在目录中的模型构成模型不匹配。
pub(crate) fn model_mismatches(model: &str, info: &ModelInfo) -> bool {
    !model.trim().is_empty() && !info.available_models.contains(model)
}

/// 判断记录是否为权威线程设置事件。
fn is_thread_settings_applied(record: &Value, payload: &Value) -> bool {
    record.get("type").and_then(Value::as_str) == Some("event_msg")
        && payload.get("type").and_then(Value::as_str) == Some("thread_settings_applied")
}

/// 判断权威记录的顶层 timestamp 是否能被 Codex 接受。
///
/// Codex 只识别纯 RFC3339 时间戳（结尾 `Z` 或标准偏移）；带时区名的
/// Zoned 字符串（如 `...+08:00[Asia/Shanghai]`）会被忽略，因此这类记录
/// 不构成权威，扫描与修复都必须跳过。注意 jiff 的 `Timestamp` 解析接受
/// RFC 9557 时区标注，必须额外排除 `[` 注解。
fn has_parseable_rfc3339_timestamp(record: &Value) -> bool {
    record
        .get("timestamp")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.contains('[') && value.parse::<jiff::Timestamp>().is_ok())
}

fn nonempty(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// 任务 provider 统一取值：DB `model_provider` 非空优先，缺失回退活动分片权威 provider。
pub(crate) fn resolve_task_provider_id<'a>(
    db_provider: Option<&'a str>,
    authority_provider: Option<&'a str>,
) -> Option<&'a str> {
    db_provider
        .and_then(nonempty)
        .or_else(|| authority_provider.and_then(nonempty))
}

/// 任务 model 统一取值：分片权威设置 → 最后一条 turn_context.model → DB 缓存列，取首个非空。
pub(crate) fn resolve_task_model_name<'a>(
    authority_model: Option<&'a str>,
    turn_context_model: Option<&'a str>,
    db_model: Option<&'a str>,
) -> Option<&'a str> {
    authority_model
        .and_then(nonempty)
        .or_else(|| turn_context_model.and_then(nonempty))
        .or_else(|| db_model.and_then(nonempty))
}

/// 全量扫描与执行前复核共用同一判定。只在当前分片内取最后一个有效字段，
/// session_meta 的创建时提供商仅作后备，不与后续权威设置重复比较。
#[derive(Debug, Clone, Default)]
pub(crate) struct RolloutAuthority {
    pub(crate) model: Option<String>,
    pub(crate) provider: Option<String>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) guardian: bool,
    unparseable: usize,
}

impl RolloutAuthority {
    pub(crate) fn observe(&mut self, record: &Value, payload: &Value) {
        if record.get("type").and_then(Value::as_str) == Some("session_meta") {
            self.guardian |= is_guardian_review_payload(payload);
            if self.cwd.is_none() {
                self.cwd = payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .and_then(nonempty)
                    .map(PathBuf::from);
            }
        }
        if record.get("type").and_then(Value::as_str) == Some("session_meta")
            && self.provider.is_none()
        {
            self.provider = payload
                .get("model_provider")
                .and_then(Value::as_str)
                .and_then(nonempty)
                .map(str::to_owned);
        }
        if !is_thread_settings_applied(record, payload) {
            return;
        }
        if !has_parseable_rfc3339_timestamp(record) {
            self.unparseable += 1;
            return;
        }
        if let Some(model) = payload
            .pointer("/thread_settings/model")
            .and_then(Value::as_str)
            .and_then(nonempty)
        {
            self.model = Some(model.to_owned());
        }
        if let Some(cwd) = payload
            .pointer("/thread_settings/cwd")
            .and_then(Value::as_str)
            .and_then(nonempty)
        {
            self.cwd = Some(PathBuf::from(cwd));
        }
        if let Some(provider) = payload
            .pointer("/thread_settings/model_provider_id")
            .and_then(Value::as_str)
            .and_then(nonempty)
        {
            self.provider = Some(provider.to_owned());
        }
    }
}

/// 两个来源分别与目标对照，任一已知冲突都要阻止 resume。
pub(crate) fn conflicting_provider(current: Option<&str>, target: &str) -> Option<String> {
    let target = nonempty(target)?;
    current
        .and_then(nonempty)
        .filter(|s| *s != target)
        .map(str::to_owned)
}

/// 从 Codex global state 读取侧边栏任务标题（thread id → 标题）。
///
/// 只读读取 `sessions_root` 同级（即 `~/.codex`）下的
/// 从 `.codex-global-state.sqlite` 读取侧边栏标题；库缺失或字段缺失时返回空表。
/// 非空字符串都静默跳过——标题只是展示优化，绝不成为故障点。
fn load_sidebar_titles(sessions_root: &Path) -> HashMap<String, String> {
    sessions_root
        .parent()
        .map(crate::global_state::load_sidebar_titles)
        .unwrap_or_default()
}

/// app-server 状态库（`~/.codex/state_*.sqlite`）的线程展示信息索引。
///
/// 这是 `thread/list` 的 `useStateDbOnly` 模式读取的同一个库：
/// `threads.name` 是 Codex 侧边栏原标题（实测覆盖率远高于 global-state
/// JSON 里的自动摘要），`threads.project_id` 连 `projects` 表可取项目名。
#[derive(Default)]
struct StateDbIndex {
    migration_schema: bool,
    bindings: HashMap<String, ThreadBinding>,
    /// thread id → 任务名（`name` 优先，缺省回退 `title`）。
    titles: HashMap<String, String>,
    /// thread id → 项目名（`threads.project_id` → `projects.name`）。
    projects: HashMap<String, String>,
    /// thread id → thread_source（如 `guardian_review`，用于过滤自动修复范围）。
    sources: HashMap<String, String>,
}

#[derive(Default)]
struct ThreadBinding {
    provider: Option<String>,
    model: Option<String>,
    rollout_path: Option<PathBuf>,
    archived: Option<bool>,
}

impl ThreadBinding {
    // 两列独立探测，部分迁移的表也能保留可用的证据。
    fn columns(columns: &HashSet<String>) -> [&'static str; 2] {
        let column = |name| if columns.contains(name) { name } else { "NULL" };
        [column("model_provider"), column("rollout_path")]
    }

    fn read(row: &rusqlite::Row<'_>) -> Self {
        Self {
            provider: row.get(0).ok(),
            model: None,
            archived: None,
            rollout_path: row
                .get::<_, String>(1)
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
        }
    }

    fn preferred_path(&self, sessions_root: &Path) -> Option<PathBuf> {
        let path = self.rollout_path.as_ref()?;
        let base = if path.is_absolute() {
            path.clone()
        } else if path.starts_with("sessions") {
            sessions_root.parent()?.join(path)
        } else {
            sessions_root.join(path)
        };
        if base.is_file() {
            return Some(base);
        }
        if base.extension().is_some_and(|e| e == "jsonl") {
            if let Some(name) = base.file_name() {
                let mut zst_name = name.to_os_string();
                zst_name.push(".zst");
                let zst = base.with_file_name(zst_name);
                if zst.is_file() {
                    return Some(zst);
                }
            }
        }
        Some(base)
    }
}

/// 统一扫描使用的展示索引：thread id → 任务名 / 项目名。
pub struct DisplayIndex {
    pub titles: HashMap<String, String>,
    pub projects: HashMap<String, String>,
    pub sources: HashMap<String, String>,
}

/// 加载展示索引：状态库优先，global-state 自动摘要补标题空缺。
///
/// 项目名优先级：global-state 用户归属 > 状态库 project_id > cwd 目录名兜底。
/// cwd 兜底对「先无项目创建、后被归入项目」的线程会显示成
/// `codex-threads-<id>` 这类无意义目录名，所以 global-state 必须最优先
///（实测：状态库 project_id 可能为 NULL，但 global-state
/// 已归入 neowand-arts）。
pub fn load_display_index(sessions_root: &Path) -> DisplayIndex {
    let db = load_state_db_index(sessions_root);
    let sidebar = load_sidebar_titles(sessions_root);
    let mut titles = db.titles;
    for (thread_id, title) in sidebar {
        titles.entry(thread_id).or_insert(title);
    }
    let mut projects = db.projects;
    if let Some(home) = sessions_root.parent() {
        for (thread_id, name) in global_project_names(home) {
            projects.insert(thread_id, name);
        }
    }
    DisplayIndex {
        titles,
        projects,
        sources: db.sources,
    }
}

/// global-state 的项目归属展示名：thread_id → 项目名（仅 `.codex-global-state.sqlite`）。
pub fn global_project_names(codex_home: &Path) -> HashMap<String, String> {
    crate::global_state::load_project_names(codex_home)
}

/// 在 codex_home 下找版本号最大的 `state_<N>.sqlite`。
fn find_state_db(codex_home: &Path) -> Option<PathBuf> {
    crate::codex_paths::find_latest_state_db(codex_home)
}

/// 状态库只允许只读打开。不可用时仍可根据 rollout 判断。
pub(crate) fn open_state_db(
    sessions_root: &Path,
) -> Option<(rusqlite::Connection, HashSet<String>)> {
    let db_path = find_state_db(sessions_root.parent()?)?;
    let conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;

    // 列存在性探测：state DB 的 schema 未文档化，缺列时降级而不是报错。
    let columns: HashSet<String> = conn
        .prepare("PRAGMA table_info(threads)")
        .and_then(|mut stmt| {
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            Ok(rows.flatten().collect())
        })
        .unwrap_or_default();
    columns.contains("id").then_some((conn, columns))
}

/// 单一事实源：检查 `state_<N>.sqlite` 是否具备迁移所需的全部列且为 `state_5.sqlite`。
pub(crate) fn has_migration_schema(sessions_root: &Path, columns: &HashSet<String>) -> bool {
    [
        "archived",
        "project_id",
        "thread_source",
        "model_provider",
        "rollout_path",
        "model",
        "cwd",
        "reasoning_effort",
    ]
    .iter()
    .all(|key| columns.contains(*key))
        && sessions_root
            .parent()
            .and_then(find_state_db)
            .is_some_and(|p| p.ends_with("state_5.sqlite"))
}

/// 一次扫描共用的提供商登记与配置可用性快照（只读解析一次 config.toml / 已注册 provider 列表）。
#[derive(Debug, Clone, Default)]
pub(crate) struct ProviderRegistryStatus {
    registered: HashSet<String>,
    unusable: HashSet<String>,
    models_by_provider: HashMap<String, HashSet<String>>,
}

fn catalog_slugs_at(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    val.get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("slug").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn catalog_halcyon_fallback(codex_home: &Path) -> HashSet<String> {
    let mut slugs = Vec::new();
    if let Ok(text) = std::fs::read_to_string(codex_home.join("config.toml")) {
        if let Ok(val) = toml::from_str::<toml::Value>(text.trim_start_matches('\u{feff}')) {
            if let Some(rel) = val.get("model_catalog_json").and_then(toml::Value::as_str) {
                slugs.extend(catalog_slugs_at(&codex_home.join(rel)));
            }
        }
    }
    slugs.extend(catalog_slugs_at(
        &codex_home.join(crate::codex_integration::HALCYON_CATALOG_FILENAME),
    ));
    slugs
        .into_iter()
        .filter(|m| {
            crate::config::is_provider_model_compatible(crate::config::HALCYON_PROVIDER_ID, m)
        })
        .collect()
}

/// 从 `ModelInfo` 提取 halcyon 可用模型子集（`load_with_routes` 的该子集即当前启用路由模型）。
pub(crate) fn halcyon_models_from_info(info: &ModelInfo) -> HashSet<String> {
    info.available_models
        .iter()
        .filter(|m| {
            crate::config::is_provider_model_compatible(crate::config::HALCYON_PROVIDER_ID, m)
        })
        .cloned()
        .collect()
}

/// 合法提供商 = OpenAI 官方 + Halcyon + `config.toml` 中 `[model_providers.*]` 已登记项。
/// 同时一次构建按 provider 划分的可用模型集合，供扫描与执行共用同一模型可用性函数。
pub(crate) fn load_provider_registry_status(
    codex_home: &Path,
    info: Option<&ModelInfo>,
    halcyon_models: Option<&HashSet<String>>,
) -> ProviderRegistryStatus {
    let (_, _, registered_list) = crate::migration::list_registered_providers(codex_home);
    let mut registered: HashSet<String> = [
        "openai".to_string(),
        crate::config::HALCYON_PROVIDER_ID.to_string(),
    ]
    .into_iter()
    .collect();
    registered.extend(registered_list.into_iter().map(|p| p.id));

    let mut base_urls = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(codex_home.join("config.toml")) {
        if let Ok(val) = toml::from_str::<toml::Value>(text.trim_start_matches('\u{feff}')) {
            if let Some(tables) = val.get("model_providers").and_then(toml::Value::as_table) {
                for (id, table) in tables {
                    let url = table
                        .get("base_url")
                        .and_then(toml::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    base_urls.insert(id.trim().to_string(), url);
                }
            }
        }
    }
    let mut unusable = HashSet::new();
    // openai 有内置默认地址；halcyon 必须配置代理 base_url 才可被 Codex 加载。
    if !base_urls
        .get(crate::config::HALCYON_PROVIDER_ID)
        .is_some_and(|u| u.is_some())
    {
        unusable.insert(crate::config::HALCYON_PROVIDER_ID.to_string());
    }
    let mut models_by_provider = HashMap::new();
    if info.is_some() || halcyon_models.is_some() {
        let hcy_set: HashSet<String> = match halcyon_models {
            Some(set) => set
                .iter()
                .filter(|m| {
                    crate::config::is_provider_model_compatible(
                        crate::config::HALCYON_PROVIDER_ID,
                        m,
                    )
                })
                .cloned()
                .collect(),
            None => catalog_halcyon_fallback(codex_home),
        };
        models_by_provider.insert(crate::config::HALCYON_PROVIDER_ID.to_string(), hcy_set);
    }
    if let Some(info) = info {
        let mut openai_set: HashSet<String> = info
            .available_models
            .iter()
            .filter(|m| crate::config::is_provider_model_compatible("openai", m))
            .cloned()
            .collect();
        openai_set.extend(crate::migration::read_models_cache_candidates(
            codex_home, "openai",
        ));
        models_by_provider.insert("openai".to_string(), openai_set);
        if info.default_provider != crate::config::HALCYON_PROVIDER_ID
            && info.default_provider != "openai"
        {
            let custom_set = info
                .available_models
                .iter()
                .filter(|m| crate::config::is_provider_model_compatible(&info.default_provider, m))
                .cloned()
                .collect();
            models_by_provider.insert(info.default_provider.clone(), custom_set);
        }
    }
    ProviderRegistryStatus {
        registered,
        unusable,
        models_by_provider,
    }
}

/// 只读扫描的提供商与模型问题判定结果（与跨提供商迁移资格完全分离）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProviderModelIssue {
    pub provider_mismatch: Option<String>,
    pub model_mismatch: Option<String>,
    /// `"missing"` = 提供商不存在；`"unavailable"` = 提供商失效；合法时为 `None`。
    pub provider_issue_kind: Option<String>,
}

/// 单一事实源：按任务当前 provider 判定「提供商不存在 / 提供商失效 / 模型失效」。
/// 合法但不同于全局默认 provider 时不报任何问题；存在提供商问题时不再报模型问题。
pub(crate) fn evaluate_provider_issue_and_model(
    task_provider: Option<&str>,
    model: Option<&str>,
    registry: &ProviderRegistryStatus,
    info: Option<&ModelInfo>,
) -> ProviderModelIssue {
    let Some(provider) = task_provider.and_then(nonempty) else {
        return ProviderModelIssue::default();
    };
    if !registry.registered.contains(provider) {
        return ProviderModelIssue {
            provider_mismatch: Some(provider.to_string()),
            model_mismatch: None,
            provider_issue_kind: Some("missing".to_string()),
        };
    }
    if registry.unusable.contains(provider) {
        return ProviderModelIssue {
            provider_mismatch: Some(provider.to_string()),
            model_mismatch: None,
            provider_issue_kind: Some("unavailable".to_string()),
        };
    }
    let model_mismatch = if info.is_some() {
        model.and_then(nonempty).and_then(|m| {
            if is_model_available_for_task_provider(m, provider, registry) {
                None
            } else {
                Some(m.to_string())
            }
        })
    } else {
        None
    };
    ProviderModelIssue {
        provider_mismatch: None,
        model_mismatch,
        provider_issue_kind: None,
    }
}

/// 扫描与离线模型修复共用的单一模型可用性判定：前缀兼容 + 该 provider 自身可用集合。
/// 不引用其他 provider 的目录，非 halcyon 未提供独立目录时不误判模型不存在。
pub(crate) fn is_model_available_for_task_provider(
    model: &str,
    task_provider: &str,
    registry: &ProviderRegistryStatus,
) -> bool {
    let m = model.trim();
    if m.is_empty() || !crate::config::is_provider_model_compatible(task_provider, m) {
        return false;
    }
    if task_provider == crate::config::HALCYON_PROVIDER_ID {
        registry
            .models_by_provider
            .get(task_provider)
            .is_some_and(|s| s.contains(m))
    } else if let Some(set) = registry
        .models_by_provider
        .get(task_provider)
        .filter(|s| !s.is_empty())
    {
        set.contains(m)
    } else {
        true
    }
}

fn sessions_codex_home(sessions_root: &Path) -> &Path {
    if sessions_root.file_name().is_some_and(|n| n == "sessions") {
        sessions_root.parent().unwrap_or(sessions_root)
    } else {
        sessions_root
    }
}

/// 跨模块共享的迁移资格校验输入。
pub(crate) struct MigrationEligibilityInput<'a> {
    pub thread_id: &'a str,
    pub in_state_db: bool,
    pub migration_schema: bool,
    pub archived: bool,
    pub is_guardian_review: bool,
    pub has_active_shard: bool,
    pub active_is_referenced_zst: bool,
    pub has_complex_checkpoint: bool,
    pub has_lineage_break: bool,
    /// 任务当前源提供商（用于跨提供商配对，不等同于扫描 `provider_mismatch` 标记）。
    pub source_provider: Option<&'a str>,
    pub info: Option<&'a ModelInfo>,
}

/// 单一事实源：统一判定任务是否具备迁移资格与不可迁移原因。
pub(crate) fn evaluate_migration_eligibility(
    input: &MigrationEligibilityInput<'_>,
) -> (bool, Option<String>) {
    if input.archived {
        return (false, Some("已归档任务不可迁移，请先取消归档".to_string()));
    }
    if input.is_guardian_review {
        return (false, Some("自动审查任务不支持迁移".to_string()));
    }
    if !input.in_state_db || !input.migration_schema {
        return (
            false,
            Some("当前任务索引缺少迁移所需字段，暂不支持迁移".to_string()),
        );
    }
    if uuid::Uuid::parse_str(input.thread_id).is_err() {
        return (false, Some("任务 ID 非标准 UUID，不支持迁移".to_string()));
    }
    if !input.has_active_shard {
        return (false, Some("缺失活动分片文件，无法迁移".to_string()));
    }
    if input.active_is_referenced_zst {
        return (
            false,
            Some("压缩活动分片被子分片引用，暂不支持安全迁移".to_string()),
        );
    }
    if input.has_complex_checkpoint {
        return (
            false,
            Some("包含未知结构复杂检查点，暂不支持迁移".to_string()),
        );
    }
    if input.has_lineage_break {
        return (
            false,
            Some("存在血缘断链，请先修复血缘后再迁移".to_string()),
        );
    }
    let Some(info) = input.info else {
        return (
            false,
            Some("未检测到当前 Codex 默认提供商/模型配置".to_string()),
        );
    };
    let Some(src) = input.source_provider.and_then(nonempty) else {
        return (false, Some("源提供商与目标提供商须非空且不同".to_string()));
    };
    if src == info.default_provider {
        return (
            false,
            Some("提供商已与当前活跃提供商一致，无需迁移".to_string()),
        );
    }
    if !crate::config::is_supported_migration_pair(src, info.default_provider.as_str()) {
        return (false, Some("源提供商与目标提供商须非空且不同".to_string()));
    }
    (true, None)
}

fn load_state_db_index(sessions_root: &Path) -> StateDbIndex {
    let mut index = StateDbIndex::default();
    let Some((conn, columns)) = open_state_db(sessions_root) else {
        return index;
    };
    let has_name = columns.contains("name");
    let has_title = columns.contains("title");
    let has_project_id = columns.contains("project_id");
    let has_source = columns.contains("thread_source");
    index.migration_schema = has_migration_schema(sessions_root, &columns);

    let project_names: HashMap<String, String> = if has_project_id {
        conn.prepare("SELECT id, name FROM projects")
            .and_then(|mut stmt| {
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                Ok(rows
                    .flatten()
                    .map(|(id, name)| (id, name.trim().to_string()))
                    .filter(|(_, name)| !name.is_empty())
                    .collect())
            })
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    let [provider, rollout_path] = ThreadBinding::columns(&columns);
    let select_cols = [
        provider,
        rollout_path,
        "id",
        if has_name { "name" } else { "NULL" },
        if has_title { "title" } else { "NULL" },
        if has_project_id { "project_id" } else { "NULL" },
        if has_source { "thread_source" } else { "NULL" },
        if columns.contains("archived") {
            "archived"
        } else {
            "NULL"
        },
        if columns.contains("model") {
            "model"
        } else {
            "NULL"
        },
    ]
    .join(", ");
    if let Ok(mut stmt) = conn.prepare(&format!("SELECT {select_cols} FROM threads")) {
        if let Ok(rows) = stmt.query_map([], |row| {
            let mut binding = ThreadBinding::read(row);
            binding.archived = row.get(7).ok();
            binding.model = row
                .get::<_, String>(8)
                .ok()
                .filter(|s| !s.trim().is_empty());
            Ok((
                binding,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3).ok(),
                row.get::<_, String>(4).ok(),
                row.get::<_, String>(5).ok(),
                row.get::<_, String>(6).ok(),
            ))
        }) {
            for row in rows.flatten() {
                let (binding, thread_id, name, title, project_id, source) = row;
                index.bindings.insert(thread_id.clone(), binding);
                if let Some(source) = source.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    index.sources.insert(thread_id.clone(), source.to_string());
                }
                let best = name
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .or_else(|| title.as_deref().map(str::trim).filter(|t| !t.is_empty()));
                if let Some(best) = best {
                    index.titles.insert(thread_id.clone(), best.to_string());
                }
                if let Some(project_name) =
                    project_id.as_deref().and_then(|pid| project_names.get(pid))
                {
                    index
                        .projects
                        .entry(thread_id)
                        .or_insert_with(|| project_name.clone());
                }
            }
        }
    }
    index
}

fn load_thread_binding(sessions_root: &Path, thread_id: &str) -> Option<ThreadBinding> {
    let (conn, columns) = open_state_db(sessions_root)?;
    let [provider, path] = ThreadBinding::columns(&columns);
    let model = if columns.contains("model") {
        "model"
    } else {
        "NULL"
    };
    conn.query_row(
        &format!("SELECT {provider}, {path}, {model} FROM threads WHERE id = ?1"),
        [thread_id],
        |row| {
            let mut b = ThreadBinding::read(row);
            b.model = row.get::<_, String>(2).ok();
            Ok(b)
        },
    )
    .ok()
}

/// 逐行读取（自动支持 `.jsonl` 与 `.jsonl.zst`，带解压上限防炸弹）。
/// 损坏的 JSON 或 UTF-8 只跳过本行，不能遮住后面的有效记录。
fn rollout_records(path: &Path, metadata_only: bool) -> impl Iterator<Item = Value> {
    const MAX_DECODED_BYTES: u64 = crate::codex_paths::MAX_SHARD_BYTES;
    static META: std::sync::LazyLock<regex::bytes::Regex> = std::sync::LazyLock::new(|| {
        regex::bytes::Regex::new("session_meta|thread_settings_applied|turn_context").unwrap()
    });
    let reader: Option<BufReader<Box<dyn Read>>> = File::open(path).ok().and_then(|file| {
        let stream: Box<dyn Read> = if crate::repair::is_compressed_shard(path) {
            let mut decoder = zstd::stream::read::Decoder::new(file).ok()?;
            decoder
                .window_log_max(crate::codex_paths::ZSTD_WINDOW_LOG_MAX)
                .ok()?;
            Box::new(decoder.take(MAX_DECODED_BYTES))
        } else {
            Box::new(file)
        };
        Some(BufReader::with_capacity(64 * 1024, stream))
    });
    let mut reader = reader;
    let mut line = Vec::new();
    std::iter::from_fn(move || {
        let r = reader.as_mut()?;
        loop {
            line.clear();
            if r.read_until(b'\n', &mut line).ok()? == 0 {
                return None;
            }
            if metadata_only && !META.is_match(&line) {
                continue;
            }
            if let Ok(record) = serde_json::from_slice(&line) {
                return Some(record);
            }
        }
    })
}

/// 只读指定分片，校验归属以排除陈旧路径和文件名子串误匹配。
pub(crate) fn read_thread_authority(path: &Path, thread_id: &str) -> Option<RolloutAuthority> {
    let mut authority = RolloutAuthority::default();
    let mut matched = false;
    for record in rollout_records(path, true) {
        let Some(payload) = record.get("payload") else {
            continue;
        };
        if !matched {
            if let Some(id) = extract_thread_id(payload) {
                if id != thread_id {
                    return None;
                }
                matched = true;
            }
        }
        authority.observe(&record, payload);
    }
    matched.then_some(authority)
}

/// 模型修复执行前按 id 复核，不读取整张 threads 表或其他线程的对话。
/// 库中已确认的冲突直接返回，缺库、缺列、路径失效时仍检查分片。
pub fn thread_provider_mismatch(
    sessions_root: &Path,
    thread_id: &str,
    target_provider: &str,
) -> Option<String> {
    let thread_id = nonempty(thread_id)?;
    let target = nonempty(target_provider)?;
    let binding = load_thread_binding(sessions_root, thread_id).unwrap_or_default();
    if let Some(conflict) = conflicting_provider(binding.provider.as_deref(), target) {
        return Some(conflict);
    }
    let authority = read_bound_authority(sessions_root, &binding, thread_id)?;
    conflicting_provider(authority.provider.as_deref(), target)
}

fn read_bound_authority(
    sessions_root: &Path,
    binding: &ThreadBinding,
    thread_id: &str,
) -> Option<RolloutAuthority> {
    binding
        .preferred_path(sessions_root)
        .and_then(|p| p.canonicalize().ok())
        .filter(|p| {
            crate::repair::is_rollout_shard(p)
                && sessions_root
                    .canonicalize()
                    .is_ok_and(|root| p.starts_with(root))
        })
        .and_then(|p| read_thread_authority(&p, thread_id))
        .or_else(|| {
            let mut paths =
                crate::repair::collect_thread_files(&[sessions_root.to_path_buf()], thread_id);
            paths.sort_by_cached_key(|p| (p.metadata().and_then(|m| m.modified()).ok(), p.clone()));
            paths
                .iter()
                .rev()
                .find_map(|p| read_thread_authority(p, thread_id))
        })
}

/// 读取任务当前生效的提供商：状态库 `model_provider` 优先，缺失时回退活动分片权威设置。
pub(crate) fn thread_current_provider(sessions_root: &Path, thread_id: &str) -> Option<String> {
    let thread_id = nonempty(thread_id)?;
    let binding = load_thread_binding(sessions_root, thread_id).unwrap_or_default();
    if let Some(provider) = binding.provider.as_deref().and_then(nonempty) {
        return Some(provider.to_string());
    }
    read_bound_authority(sessions_root, &binding, thread_id).and_then(|a| a.provider)
}

/// 读取指定任务最新权威设置中的工作目录，供独立目录修复复核。
pub fn thread_cwd(sessions_root: &Path, thread_id: &str) -> Option<PathBuf> {
    let thread_id = nonempty(thread_id)?;
    let binding = load_thread_binding(sessions_root, thread_id).unwrap_or_default();
    let authority = binding
        .preferred_path(sessions_root)
        .and_then(|p| p.canonicalize().ok())
        .filter(|p| {
            crate::repair::is_rollout_shard(p)
                && sessions_root
                    .canonicalize()
                    .is_ok_and(|root| p.starts_with(root))
        })
        .and_then(|p| read_thread_authority(&p, thread_id))
        .or_else(|| {
            let mut paths =
                crate::repair::collect_thread_files(&[sessions_root.to_path_buf()], thread_id);
            paths.sort_by_cached_key(|p| (p.metadata().and_then(|m| m.modified()).ok(), p.clone()));
            paths
                .iter()
                .rev()
                .find_map(|p| read_thread_authority(p, thread_id))
        })?;
    authority.cwd
}

/// 状态库中的活动路径优先于修改时间。Windows 上库中可能带有扩展路径前缀。
fn active_shard<'a>(files: &'a [ScannedFile], preferred: Option<&Path>) -> Option<&'a ScannedFile> {
    if let Some(path) = preferred {
        if let Some(active) = files.iter().find(|f| f.path == path) {
            return Some(active);
        }
        if let Ok(path) = path.canonicalize() {
            if let Some(active) = files
                .iter()
                .find(|f| f.path.canonicalize().is_ok_and(|p| p == path))
            {
                return Some(active);
            }
        }
    }
    files.iter().max_by_key(|f| (f.modified, &f.path))
}

/// 扫描会话目录，返回模型或提供商不匹配的线程（供集成测试与只读诊断复用）。
/// 历史分片只参与明细展示。
pub fn scan_model_mismatches(sessions_root: &Path, info: &ModelInfo) -> Vec<TaskModelReport> {
    scan_for_threads(sessions_root, info, None)
}

/// 自动扫描仅解析目标线程的模型元数据。完整扫描保留历史明细和标题回退。
pub(crate) fn scan_for_threads(
    sessions_root: &Path,
    info: &ModelInfo,
    selected: Option<&HashSet<String>>,
) -> Vec<TaskModelReport> {
    scan_for_threads_with_options(sessions_root, info, selected, false)
}

/// 支持可选纳入 `archived_sessions`（归档任务仅只读诊断，`can_migrate` 恒为 `false`）。
pub(crate) fn scan_for_threads_with_options(
    sessions_root: &Path,
    info: &ModelInfo,
    selected: Option<&HashSet<String>>,
    include_archived: bool,
) -> Vec<TaskModelReport> {
    if selected.is_some_and(HashSet::is_empty) {
        return Vec::new();
    }
    let state_db = load_state_db_index(sessions_root);
    let mut thread_map: HashMap<String, ScannedThread> = HashMap::new();

    let mut roots = vec![(sessions_root.to_path_buf(), false)];
    if include_archived {
        if let Some(home) = sessions_root.parent() {
            let archived_root = crate::codex_paths::archived_sessions_dir(home);
            if archived_root.is_dir() {
                roots.push((archived_root, true));
            }
        }
    }

    let mut stack = roots;
    while let Some((dir, in_archived)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push((p, in_archived));
            } else if kind.is_file() && crate::repair::is_rollout_shard(&p) {
                if let Some(ids) = selected {
                    if let Some(owner) = crate::repair::shard_owner_id(&p) {
                        if uuid::Uuid::parse_str(&owner).is_ok() && !ids.contains(&owner) {
                            continue;
                        }
                    }
                }
                let mut thread_id = String::new();
                let mut project: Option<String> = None;
                let mut first_user_message: Option<String> = None;
                let mut mismatched: Vec<(String, String)> = Vec::new();
                let mut seen_fields: HashSet<String> = HashSet::new();
                let mut authority = RolloutAuthority::default();
                let mut last_turn_context_model: Option<String> = None;
                let mut guardian = false;

                for record in rollout_records(&p, selected.is_some()) {
                    let Some(payload) = record.get("payload") else {
                        continue;
                    };

                    if thread_id.is_empty() {
                        if let Some(id) = extract_thread_id(payload) {
                            if selected.is_some_and(|ids| !ids.contains(id)) {
                                break;
                            }
                            thread_id = id.to_string();
                        }
                    }
                    authority.observe(&record, payload);
                    if record.get("type").and_then(Value::as_str) == Some("session_meta") {
                        guardian |= is_guardian_review_payload(payload);
                    }
                    // 项目名：session_meta.cwd 的目录名（turn_context.cwd 兜底，
                    // 两者指向同一工作目录）。
                    if project.is_none() {
                        if let Some(cwd) = payload.pointer("/cwd").and_then(Value::as_str) {
                            // 必须用共享的跨平台解析：cwd 是写入端平台的写法，
                            // 宿主 Path::file_name() 在 macOS 上会把整条
                            // `F:\\Projects\\X` 当成一个文件名（跨平台写入端的真实形态）。
                            project = crate::unified_scan::project_name_from_cwd(cwd);
                        }
                    }
                    // 标题回退链第二档：首条用户消息前 40 字。
                    if first_user_message.is_none()
                        && record.get("type").and_then(Value::as_str) == Some("response_item")
                        && payload.get("type").and_then(Value::as_str) == Some("message")
                        && payload.get("role").and_then(Value::as_str) == Some("user")
                    {
                        if let Some(text) = payload
                            .pointer("/content/0/text")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                        {
                            first_user_message = Some(text.chars().take(40).collect::<String>());
                        }
                    }
                    if record.get("type").and_then(Value::as_str) == Some("turn_context") {
                        if let Some(model) = payload.pointer("/model").and_then(Value::as_str) {
                            last_turn_context_model = Some(model.to_string());
                        }
                    }
                    for (field, model) in extract_model_fields(&record, payload) {
                        if model_mismatches(&model, info) && seen_fields.insert(field.clone()) {
                            mismatched.push((field, model));
                        }
                    }
                }

                // 线程级判定需要看到该线程的所有分片（最新分片可能完全干净，
                // 但它决定 Codex 实际恢复的模型），所以这里按 thread 全量收集，
                // 判定延后到聚合阶段。
                if !thread_id.is_empty() {
                    let entry = thread_map.entry(thread_id).or_default();
                    entry.guardian |= guardian;
                    entry.in_archived_dir |= in_archived;
                    if entry.project.is_none() {
                        entry.project = project;
                    }
                    if entry.first_user_message.is_none() {
                        entry.first_user_message = first_user_message;
                    }
                    entry.files.push(ScannedFile {
                        path: p.clone(),
                        modified: p.metadata().and_then(|m| m.modified()).ok(),
                        fields: mismatched,
                        authority,
                        last_turn_context_model,
                    });
                }
            }
        }
    }

    // 展示信息第一档：app-server 状态库（threads.name → title；projects.name
    // 连表取项目名）。global-state JSON 的自动摘要、rollout 首条用户消息、
    // cwd 目录名依次作为回退。全部只读、全容错。
    let sidebar_titles = load_sidebar_titles(sessions_root);
    let registry = load_provider_registry_status(
        sessions_codex_home(sessions_root),
        Some(info),
        Some(&halcyon_models_from_info(info)),
    );

    let mut tasks: Vec<TaskModelReport> = thread_map
        .into_iter()
        .filter_map(|(thread_id, scanned)| {
            let thread_source = state_db.sources.get(&thread_id).cloned();
            if scanned.guardian || thread_source.as_deref() == Some(GUARDIAN_REVIEW_SOURCE) {
                return None;
            }
            let binding = state_db.bindings.get(&thread_id);
            let archived =
                binding.is_some_and(|b| b.archived == Some(true)) || scanned.in_archived_dir;
            if !include_archived && archived {
                return None;
            }
            let preferred = binding.and_then(|b| b.preferred_path(sessions_root));
            let latest = active_shard(&scanned.files, preferred.as_deref())?;
            let task_provider = resolve_task_provider_id(
                binding.and_then(|b| b.provider.as_deref()),
                latest.authority.provider.as_deref(),
            );
            let current_model = resolve_task_model_name(
                latest.authority.model.as_deref(),
                latest.last_turn_context_model.as_deref(),
                binding.and_then(|b| b.model.as_deref()),
            )
            .map(str::to_string)
            .unwrap_or_default();
            let issue = evaluate_provider_issue_and_model(
                task_provider,
                Some(&current_model),
                &registry,
                Some(info),
            );
            let provider_mismatch = issue.provider_mismatch;
            let model_mismatch = issue.model_mismatch;
            let provider_issue_kind = issue.provider_issue_kind;
            let model_issue = model_mismatch.is_some();
            if !model_issue && provider_mismatch.is_none() {
                return None;
            }
            let (base_can_migrate, _) =
                evaluate_migration_eligibility(&MigrationEligibilityInput {
                    thread_id: &thread_id,
                    in_state_db: binding.is_some(),
                    migration_schema: state_db.migration_schema,
                    archived,
                    is_guardian_review: false,
                    has_active_shard: true,
                    active_is_referenced_zst: false,
                    has_complex_checkpoint: false,
                    has_lineage_break: false,
                    source_provider: task_provider,
                    info: Some(info),
                });
            let can_migrate = base_can_migrate
                && binding.is_some_and(|b| {
                    b.archived == Some(false) && b.provider == latest.authority.provider
                })
                && preferred.as_deref().is_some_and(|p| {
                    p == latest.path
                        || p.canonicalize().is_ok_and(|path| {
                            latest.path.canonicalize().as_ref().ok() == Some(&path)
                        })
                });

            let unparseable_authority = scanned.files.iter().map(|f| f.authority.unparseable).sum();
            let mut files: Vec<ScannedFile> = scanned
                .files
                .into_iter()
                .filter(|f| model_issue && !f.fields.is_empty())
                .collect();
            files.sort_by(|a, b| a.path.cmp(&b.path));

            let mismatch_count = files.iter().map(|f| f.fields.len()).sum();
            let mut file_reports = Vec::new();
            for file in files {
                file_reports.push(FileModelReport {
                    path: file.path,
                    fields: file.fields.into_iter().map(|(f, _)| f).collect(),
                    changed_fields: Vec::new(),
                    backup_path: None,
                    unparseable_authority: file.authority.unparseable,
                    error: None,
                });
            }

            // 标题回退链：侧边栏标题 → 首条用户消息；都没有则留 None，
            // 由前端回退到短 thread id。
            let title = state_db
                .titles
                .get(&thread_id)
                .cloned()
                .or_else(|| sidebar_titles.get(&thread_id).cloned())
                .or(scanned.first_user_message);
            let project = state_db
                .projects
                .get(&thread_id)
                .cloned()
                .or(scanned.project);
            Some(TaskModelReport {
                thread_id,
                title,
                project,
                thread_source,
                provider_mismatch,
                model_mismatch,
                provider_issue_kind,
                can_migrate,
                archived,
                current_model,
                target_model: info.default_model.clone(),
                mismatch_count,
                unparseable_authority,
                files: file_reports,
            })
        })
        .collect();
    tasks.sort_by(|a, b| {
        b.mismatch_count
            .cmp(&a.mismatch_count)
            .then_with(|| a.thread_id.cmp(&b.thread_id))
    });
    tasks
}
