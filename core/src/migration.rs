//! 单任务迁移的预检与显式执行。

mod write;
pub use write::{
    create_state_db_snapshot, fast_repair_cwd, fast_repair_model, has_pending_migration, migrate,
    migrate_with_snapshot, BatchSnapshot, FastRepairOutcome,
};

use crate::migration_history::{inspect, ReplayReport};
use crate::model_repair::{
    conflicting_provider, open_state_db, RolloutAuthority, GUARDIAN_REVIEW_SOURCE,
};
use crate::rewrite::ModelInfo;
use serde::Serialize;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationPreview {
    pub current_provider: Option<String>,
    pub target_provider: String,
    pub current_model: Option<String>,
    pub target_model: String,
    pub provider_conflict: bool,
    pub cwd_missing: Option<bool>,
    pub stale_roots: usize,
    pub replay: Option<ReplayReport>,
    pub replay_error: Option<String>,
    pub migration_error: Option<String>,
}

#[derive(PartialEq, Eq)]
struct Binding {
    path: PathBuf,
    provider: Option<String>,
    model: Option<String>,
    cwd: Option<PathBuf>,
}

fn binding(root: &Path, id: &str) -> Result<Binding, String> {
    let (db, columns) = open_state_db(root).ok_or("无法只读打开任务索引")?;
    if !columns.contains("rollout_path") {
        return Err("当前索引无法定位活动分片".into());
    }
    let column = |key| if columns.contains(key) { key } else { "NULL" };
    let sql = format!(
        "SELECT rollout_path, {}, {}, {}, {}, {} FROM threads WHERE id = ?1",
        column("model_provider"),
        column("model"),
        column("cwd"),
        column("thread_source"),
        column("archived"),
    );
    let (mut row, source, archived) = db
        .query_row(&sql, [id], |r| {
            let optional = |idx| -> rusqlite::Result<Option<String>> {
                Ok(r.get::<_, Option<String>>(idx)?
                    .filter(|s| !s.trim().is_empty()))
            };
            let archived = r
                .get::<_, Option<bool>>(5)
                .ok()
                .flatten()
                .unwrap_or_else(|| r.get::<_, Option<i64>>(5).ok().flatten() == Some(1));
            Ok((
                Binding {
                    path: PathBuf::from(r.get::<_, String>(0)?),
                    provider: optional(1)?,
                    model: optional(2)?,
                    cwd: optional(3)?.map(PathBuf::from),
                },
                optional(4)?,
                archived,
            ))
        })
        .map_err(|_| "无法定位任务，请检查任务 ID 和本地索引")?;
    if archived {
        return Err("已归档任务不可迁移，请先取消归档".into());
    }
    if source.as_deref() == Some(GUARDIAN_REVIEW_SOURCE) {
        return Err("自动审查任务不支持迁移".into());
    }
    row.path = resolve_active_shard_path(root, &row.path)?;
    Ok(row)
}

/// 解析任务索引指向的活动分片路径（兼容 `.jsonl`、`.jsonl.zst` 及同名 `.jsonl.zst` 压缩回退）。
/// 严格校验位于 `sessions` 根内、不含 `..`、非网络路径且以 `rollout-` 开头。
pub(crate) fn resolve_active_shard_path(root: &Path, raw_path: &Path) -> Result<PathBuf, String> {
    let rel = raw_path.strip_prefix("sessions").unwrap_or(raw_path);
    let candidate = root.join(rel);
    if candidate
        .components()
        .any(|c| c == std::path::Component::ParentDir)
        || is_network_path(&candidate)
    {
        return Err("活动分片不在会话目录内".into());
    }
    let resolved = match candidate.canonicalize() {
        Ok(p) => p,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && candidate.extension().is_some_and(|ext| ext == "jsonl") =>
        {
            let mut zst_name = candidate
                .file_name()
                .ok_or("不支持的活动分片路径")?
                .to_os_string();
            zst_name.push(".zst");
            candidate
                .with_file_name(zst_name)
                .canonicalize()
                .map_err(|_| "索引指向的活动分片不存在或不可读")?
        }
        Err(_) => return Err("索引指向的活动分片不存在或不可读".into()),
    };
    if !resolved.starts_with(root)
        || !resolved.is_file()
        || !crate::repair::is_rollout_shard(&resolved)
        || !resolved
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("rollout-"))
    {
        return Err("不支持的活动分片路径".into());
    }
    Ok(resolved)
}

#[cfg(windows)]
pub(crate) fn is_network_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(), Some(Component::Prefix(prefix))
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

#[cfg(not(windows))]
pub(crate) fn is_network_path(_: &Path) -> bool {
    false
}

fn missing(path: &Path) -> Option<bool> {
    if !path.is_absolute() || is_network_path(path) {
        return None;
    }
    match path.metadata() {
        Ok(meta) => Some(!meta.is_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(true),
        Err(_) => None,
    }
}

/// 限制单行内存和总输入量，可识别分片中的权威设置。回放完整性由 inspect 另行检查。
fn read_authority(path: &Path, id: &str) -> Result<RolloutAuthority, String> {
    let max_bytes: u64 = crate::codex_paths::MAX_SHARD_BYTES;
    let max_line: u64 = crate::codex_paths::MAX_LINE_BYTES;
    let file = std::fs::File::open(path).map_err(|_| "无法读取活动分片")?;
    let stream: Box<dyn Read> = if crate::repair::is_compressed_shard(path) {
        let mut decoder = zstd::stream::read::Decoder::new(file).map_err(|_| "无法解压活动分片")?;
        decoder
            .window_log_max(crate::codex_paths::ZSTD_WINDOW_LOG_MAX)
            .map_err(|_| "无法解压活动分片")?;
        Box::new(decoder)
    } else {
        Box::new(file)
    };
    let mut reader = BufReader::new(stream);
    let mut authority = RolloutAuthority::default();
    let mut remaining = max_bytes;
    let mut line = Vec::new();
    loop {
        line.clear();
        let limit = remaining.min(max_line);
        let size = (&mut reader)
            .take(limit + 1)
            .read_until(b'\n', &mut line)
            .map_err(|_| "无法读取活动分片")? as u64;
        if size == 0 {
            break;
        }
        if size > limit {
            return Err("活动分片超过预检资源上限".into());
        }
        let first = remaining == max_bytes;
        remaining -= size;
        let record = serde_json::from_slice::<Value>(&line).ok();
        if first
            && !record.as_ref().is_some_and(|r| {
                r["type"] == "session_meta"
                    && r["payload"]
                        .get("id")
                        .or_else(|| r["payload"].get("session_id"))
                        .and_then(Value::as_str)
                        == Some(id)
            })
        {
            return Err("无法确认活动分片归属".into());
        }
        if let Some(record) = &record {
            authority.observe(record, &record["payload"]);
        }
    }
    if remaining == max_bytes {
        return Err("活动分片为空".into());
    }
    Ok(authority)
}

/// 未经索引确认的路径不按文件名或修改时间猜测，避免预检了错误的历史。
pub fn preview(home: &Path, input: &str, info: &ModelInfo) -> Result<MigrationPreview, String> {
    let id = crate::repair::parse_thread_id(input);
    let id = uuid::Uuid::parse_str(&id)
        .map_err(|_| "请输入有效的任务 ID 或深链")?
        .to_string();
    let root = crate::codex_paths::sessions_dir(home)
        .canonicalize()
        .map_err(|_| "找不到会话目录")?;
    let initial = binding(&root, &id)?;
    let stamp = || {
        let m = initial.path.metadata().map_err(|_| "无法读取分片状态")?;
        Ok::<_, String>((m.len(), m.modified().map_err(|_| "无法读取分片修改时间")?))
    };
    let before = stamp()?;
    let authority = read_authority(&initial.path, &id)?;
    if authority.guardian {
        return Err("自动审查任务不支持迁移".into());
    }
    let target = &info.default_provider;
    let mismatch = conflicting_provider(initial.provider.as_deref(), target)
        .or_else(|| conflicting_provider(authority.provider.as_deref(), target));
    let cwd_missing = match (
        initial.cwd.as_deref().and_then(missing),
        authority.cwd.as_deref().and_then(missing),
    ) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (a, b) => a.or(b),
    };
    let stale_roots = crate::roots_repair::scan_stale_roots(home)
        .into_iter()
        .find(|r| r.thread_id == id)
        .map_or(0, |r| r.stale.len());
    let (replay, replay_error) = match inspect(&root, &id, &initial.path) {
        Ok(report) => (Some(report), None),
        Err(reason) => (None, Some(reason)),
    };
    let migration_error = mismatch.as_deref().and_then(|source| {
        if replay_error.is_some() {
            None
        } else {
            write::validate_plan(home, &id, source, info).err()
        }
    });
    if stamp()? != before || initial != binding(&root, &id)? {
        return Err("任务在预检期间发生改变，请重新检查".into());
    }
    Ok(MigrationPreview {
        provider_conflict: mismatch.is_some(),
        current_provider: mismatch.or(initial.provider).or(authority.provider),
        current_model: authority.model.or(initial.model),
        target_model: info.default_model.clone(),
        target_provider: target.clone(),
        cwd_missing,
        stale_roots,
        replay,
        replay_error,
        migration_error,
    })
}

/// 暴露迁移计划校验给 `auto_repair::enqueue_provider_change` 复用。
pub(crate) fn validate_plan_for_target(
    home: &Path,
    id: &str,
    source: &str,
    info: &ModelInfo,
) -> Result<(), String> {
    write::validate_plan(home, id, source, info)
}

/// Codex `config.toml` 中已登记的提供商条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredProvider {
    pub id: String,
    pub name: String,
    pub is_active: bool,
}

/// 迁移/更改提供商弹窗中的单个候选模型展示项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationModelOption {
    pub id: String,
    pub display_name: String,
    pub group: Option<String>,
    pub real_model: String,
}

/// 目标迁移提供商的默认模型与候选清单（供任务中心与迁移对话框展示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationTargetOptions {
    pub target_provider: String,
    pub default_model: Option<String>,
    pub candidate_models: Vec<String>,
    pub candidate_model_options: Vec<MigrationModelOption>,
    pub missing_key_warning: Option<String>,
    pub source_note: String,
}

#[derive(serde::Deserialize, Default)]
struct TargetConfigToml {
    model: Option<String>,
    model_provider: Option<String>,
    profile: Option<String>,
    #[serde(default)]
    profiles: std::collections::HashMap<String, TargetProfileToml>,
}

#[derive(serde::Deserialize, Default)]
struct TargetProfileToml {
    model: Option<String>,
    model_provider: Option<String>,
}

fn read_codex_target_config(codex_home: &Path) -> (String, Option<String>) {
    let text = std::fs::read_to_string(codex_home.join("config.toml")).unwrap_or_default();
    let cfg: TargetConfigToml =
        toml::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
    let mut provider = cfg.model_provider;
    let mut model = cfg.model;
    if let Some(profile) = cfg.profile.as_deref() {
        if let Some(ov) = cfg.profiles.get(profile) {
            provider = ov.model_provider.clone().or(provider);
            model = ov.model.clone().or(model);
        }
    }
    let provider = provider
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "openai".to_string());
    let model = model
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    (provider, model)
}

pub(crate) fn read_models_cache_candidates(
    codex_home: &Path,
    target_provider: &str,
) -> Vec<String> {
    crate::config::read_bounded_optional_bytes(
        &codex_home.join("models_cache.json"),
        crate::config::MAX_OPTIONAL_MODEL_JSON_BYTES,
    )
    .ok()
    .flatten()
    .map(|bytes| models_cache_candidates_from_bytes(&bytes, target_provider))
    .unwrap_or_default()
}

pub(crate) fn models_cache_candidates_from_bytes(
    bytes: &[u8],
    target_provider: &str,
) -> Vec<String> {
    // `models_cache.json` 条目无 provider 归属标识，仅作为 Codex OpenAI 缓存候选；
    // 不得给自定义/其它 provider 充当目录证据。
    if target_provider.trim() != "openai" {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
        return Vec::new();
    };
    let items: Option<(&[Value], &str)> = val
        .get("models")
        .and_then(Value::as_array)
        .map(|a| (a.as_slice(), "slug"))
        .or_else(|| {
            val.get("data")
                .and_then(Value::as_array)
                .map(|a| (a.as_slice(), "id"))
        })
        .or_else(|| val.as_array().map(|a| (a.as_slice(), "slug")));
    let Some((items, field)) = items else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let Some(slug) = item
            .get(field)
            .or_else(|| item.get("slug"))
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if crate::config::is_provider_model_compatible(target_provider, slug)
            && seen.insert(slug.to_string())
        {
            out.push(slug.to_string());
        }
    }
    out
}

#[cfg(test)]
thread_local! {
    static TEST_LIST_REGISTERED_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_test_list_registered_calls() {
    TEST_LIST_REGISTERED_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn test_list_registered_calls() -> usize {
    TEST_LIST_REGISTERED_CALLS.with(std::cell::Cell::get)
}

/// 只读读取 Codex `config.toml` 中已登记的全部提供商：
/// 内置 `openai` + `[model_providers.*]` 下全部 table（标出当前活跃提供商）。
/// 返回 `(default_provider, default_model, providers)`。
pub fn list_registered_providers(
    codex_home: &Path,
) -> (String, Option<String>, Vec<RegisteredProvider>) {
    #[cfg(test)]
    TEST_LIST_REGISTERED_CALLS.with(|c| c.set(c.get() + 1));
    let (default_provider, default_model) = read_codex_target_config(codex_home);
    let cfg_val = std::fs::read_to_string(codex_home.join("config.toml"))
        .ok()
        .and_then(|text| toml::from_str::<toml::Value>(text.trim_start_matches('\u{feff}')).ok());
    let map = cfg_val
        .as_ref()
        .map(model_provider_names_from_toml)
        .unwrap_or_else(default_openai_provider_names);

    let mut providers: Vec<RegisteredProvider> = map
        .into_iter()
        .map(|(id, name)| RegisteredProvider {
            is_active: id == default_provider,
            id,
            name,
        })
        .collect();
    providers.sort_by(|a, b| {
        let rank = |id: &str| match id {
            "openai" => 0,
            crate::config::HALCYON_PROVIDER_ID => 1,
            _ => 2,
        };
        rank(&a.id).cmp(&rank(&b.id)).then_with(|| a.id.cmp(&b.id))
    });
    (default_provider, default_model, providers)
}

fn default_openai_provider_names() -> std::collections::BTreeMap<String, String> {
    [("openai".to_string(), "OpenAI".to_string())]
        .into_iter()
        .collect()
}

fn model_provider_names_from_toml(val: &toml::Value) -> std::collections::BTreeMap<String, String> {
    let mut map = default_openai_provider_names();
    if let Some(tables) = val.get("model_providers").and_then(toml::Value::as_table) {
        for (id, table) in tables {
            let key = id.trim();
            if key.is_empty() {
                continue;
            }
            let name = table
                .get("name")
                .and_then(toml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| key.to_string());
            map.insert(key.to_string(), name);
        }
    }
    map
}

/// 显式迁移 guard 单次配置快照：只读一次 `config.toml` 有界字节，
/// 内容哈希与「目标 provider 是否已注册」都从这一份字节得出，杜绝两次读取间变更窗口。
pub(crate) fn explicit_guard_config_snapshot(
    codex_home: &Path,
    target_provider: &str,
) -> Option<([u8; 32], bool)> {
    use sha2::{Digest, Sha256};
    let bytes = crate::config::read_bounded_bytes(
        &codex_home.join("config.toml"),
        crate::config::MAX_CONFIG_FILE_BYTES,
    )?;
    let hash: [u8; 32] = Sha256::digest(&bytes).into();
    let text = std::str::from_utf8(&bytes).ok()?;
    let val: toml::Value = toml::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let names = model_provider_names_from_toml(&val);
    Some((hash, names.contains_key(target_provider)))
}

/// 按指定的目标提供商解析默认模型与候选列表（仅接受已配置 API Key 的入口 key 集合，不传递明文密钥）。
pub fn resolve_migration_target_options_for_provider(
    codex_home: &Path,
    target_provider: &str,
    resolved: &crate::config::ResolvedConfig,
    configured_keys: &std::collections::HashSet<String>,
) -> MigrationTargetOptions {
    let target_provider = target_provider.trim().to_string();
    let (active_provider, config_model) = read_codex_target_config(codex_home);
    if target_provider == crate::config::HALCYON_PROVIDER_ID {
        let mut candidate_models = Vec::new();
        let mut candidate_model_options = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut first_with_key: Option<String> = None;
        for route in resolved.routes.iter().filter(|r| r.enabled) {
            if route.models.is_empty() {
                continue;
            }
            let group_name = {
                let g = route.display_name.trim();
                if g.is_empty() {
                    route.name.clone()
                } else {
                    g.to_string()
                }
            };
            let has_key = configured_keys.contains(&route.name);
            for model in &route.models {
                let id = crate::config::format_aggregated_model(&route.name, &model.id);
                if seen.insert(id.clone()) {
                    if has_key && first_with_key.is_none() {
                        first_with_key = Some(id.clone());
                    }
                    let display_name = model
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| model.id.clone());
                    candidate_model_options.push(MigrationModelOption {
                        id: id.clone(),
                        display_name,
                        group: Some(group_name.clone()),
                        real_model: model.id.clone(),
                    });
                    candidate_models.push(id);
                }
            }
        }
        if let Some(default_model) = first_with_key {
            return MigrationTargetOptions {
                target_provider,
                default_model: Some(default_model),
                candidate_models,
                candidate_model_options,
                missing_key_warning: None,
                source_note: "按入口顺序优先选择已配置 API Key 的首个模型".to_string(),
            };
        }
        if let Some(fallback) = candidate_models.first().cloned() {
            return MigrationTargetOptions {
                target_provider,
                default_model: Some(fallback),
                candidate_models,
                candidate_model_options,
                missing_key_warning: Some(
                    "所有已启用入口均未配置 API Key，请先配置或核对目标模型".to_string(),
                ),
                source_note: "当前无已配置 API Key 的入口，暂按入口顺序回退首个启用模型"
                    .to_string(),
            };
        }
        return MigrationTargetOptions {
            target_provider,
            default_model: None,
            candidate_models,
            candidate_model_options,
            missing_key_warning: Some("尚无可用聚合模型，请先启用入口并添加模型".to_string()),
            source_note: "未检测到任何已启用入口的聚合模型".to_string(),
        };
    }

    if target_provider == "openai" {
        return build_openai_target_options(codex_home, config_model, None);
    }

    let default_model = if active_provider == target_provider {
        config_model.filter(|m| crate::config::is_provider_model_compatible(&target_provider, m))
    } else {
        None
    };
    let candidate_models: Vec<String> = default_model.iter().cloned().collect();
    let candidate_model_options = candidate_models
        .iter()
        .map(|m| MigrationModelOption {
            id: m.clone(),
            display_name: m.clone(),
            group: None,
            real_model: m.clone(),
        })
        .collect();
    let source_note = if default_model.is_some() {
        "默认沿用 config.toml 中与目标提供商兼容的模型".to_string()
    } else {
        "请手动输入与目标提供商兼容的模型名".to_string()
    };
    MigrationTargetOptions {
        target_provider,
        default_model,
        candidate_models,
        candidate_model_options,
        missing_key_warning: None,
        source_note,
    }
}

/// 把 Codex app-server `model/list` 响应 `result.data` 映射为 `MigrationModelOption`：
/// 仅保留 picker 可见（`hidden != true`），映射 `id` / `displayName` / `real_model(model)` / `group(None)`；
/// 绝不把 `default` 别名当 `id` 或真实模型（缺 `id` 回退 `model`，反之亦然，两者皆不可用则跳过），按 `id` 去重。
pub(crate) fn openai_model_options_from_list_response(result: &Value) -> Vec<MigrationModelOption> {
    let Some(items) = result.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let clean_slug = |v: Option<&Value>| -> Option<String> {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "default")
            .map(str::to_string)
    };
    let mut out: Vec<MigrationModelOption> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in items {
        if item.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let id_opt = clean_slug(item.get("id"));
        let model_opt = clean_slug(item.get("model"));
        let Some(real_model) = model_opt.or_else(|| id_opt.clone()) else {
            continue;
        };
        let id = id_opt.unwrap_or_else(|| real_model.clone());
        if !crate::config::is_provider_model_compatible("openai", &id) {
            continue;
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        let display_name = item
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id.as_str())
            .to_string();
        out.push(MigrationModelOption {
            id,
            display_name,
            group: None,
            real_model,
        });
    }
    out
}

/// 组装官方 openai 目标选项：`model/list` 非空列表优先，失败/空列表回退 `models_cache`；
/// 兼容的 `config_model` 优先置顶并默认选中（接口空列表时同样插入），绝不把 `default` 当真实模型。
pub(crate) fn build_openai_target_options(
    codex_home: &Path,
    config_model: Option<String>,
    openai_models: Option<Vec<MigrationModelOption>>,
) -> MigrationTargetOptions {
    let config_candidate = config_model
        .map(|m| m.trim().to_string())
        .filter(|m| m != "default" && crate::config::is_provider_model_compatible("openai", m));

    let mut seen_ids = std::collections::HashSet::new();
    let server_opts: Vec<MigrationModelOption> = openai_models
        .unwrap_or_default()
        .into_iter()
        .filter(|o| !o.id.is_empty() && o.id != "default" && o.real_model != "default")
        .filter(|o| seen_ids.insert(o.id.clone()))
        .collect();

    if !server_opts.is_empty() {
        let mut options = server_opts;
        let default_model: String;
        let source_note: String;
        if let Some(ref cm) = config_candidate {
            let existing_disp = options
                .iter()
                .find(|o| &o.id == cm)
                .map(|o| o.display_name.clone());
            options.retain(|o| &o.id != cm);
            options.insert(
                0,
                MigrationModelOption {
                    id: cm.clone(),
                    display_name: existing_disp.unwrap_or_else(|| cm.clone()),
                    group: None,
                    real_model: cm.clone(),
                },
            );
            default_model = cm.clone();
            source_note =
                "默认沿用 config.toml 兼容模型，候选来自 Codex app-server model/list".to_string();
        } else {
            default_model = options[0].id.clone();
            source_note = "默认取 Codex app-server model/list 首个模型".to_string();
        }
        let candidate_models = options.iter().map(|o| o.id.clone()).collect();
        return MigrationTargetOptions {
            target_provider: "openai".to_string(),
            default_model: Some(default_model),
            candidate_models,
            candidate_model_options: options,
            missing_key_warning: None,
            source_note,
        };
    }

    // 回退：model/list 失败或空列表时沿用现有 models_cache + config_model 规则（排除 default 别名）。
    let mut candidate_models: Vec<String> = read_models_cache_candidates(codex_home, "openai")
        .into_iter()
        .filter(|m| m != "default")
        .collect();
    let default_model = config_candidate.or_else(|| candidate_models.first().cloned());
    if let Some(ref model) = default_model {
        candidate_models.retain(|m| m != model);
        candidate_models.insert(0, model.clone());
    }
    let candidate_model_options = candidate_models
        .iter()
        .map(|m| MigrationModelOption {
            id: m.clone(),
            display_name: m.clone(),
            group: None,
            real_model: m.clone(),
        })
        .collect();
    let source_note = if default_model.is_some() {
        "默认沿用兼容的官方模型（优先 config.toml，回退 models_cache.json）".to_string()
    } else {
        "未检测到官方候选模型，请手动输入目标模型".to_string()
    };
    MigrationTargetOptions {
        target_provider: "openai".to_string(),
        default_model,
        candidate_models,
        candidate_model_options,
        missing_key_warning: None,
        source_note,
    }
}

/// 显式按目标提供商解析候选；openai 分支可注入上层已拉取的 `model/list` 选项（非 openai 分支原样委托）。
pub fn resolve_migration_target_options_for_provider_with_models(
    codex_home: &Path,
    target_provider: &str,
    resolved: &crate::config::ResolvedConfig,
    configured_keys: &std::collections::HashSet<String>,
    openai_models: Option<Vec<MigrationModelOption>>,
) -> MigrationTargetOptions {
    if target_provider.trim() == "openai" {
        let (_, config_model) = read_codex_target_config(codex_home);
        build_openai_target_options(codex_home, config_model, openai_models)
    } else {
        resolve_migration_target_options_for_provider(
            codex_home,
            target_provider,
            resolved,
            configured_keys,
        )
    }
}

const OPENAI_MODEL_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// 生产入口：定位本机捆绑 `codex.exe`，在系统临时目录隔离 `CODEX_HOME` 中只读调用 `model/list`。
/// 找不到可执行文件、启动失败、超时或 RPC 错误均返回 `None`（由上层回退），绝不启动推理 turn。
pub fn fetch_openai_model_list_options(codex_home: &Path) -> Option<Vec<MigrationModelOption>> {
    let codex_exe = crate::appserver::default_install_root()
        .and_then(|root| crate::appserver::find_codex_exe(&root))?;
    fetch_openai_model_list_with(codex_home, &codex_exe, &std::env::temp_dir())
}

/// 隔离 `model/list` 拉取（可注入 mock 可执行文件与临时根目录用于测试）。
/// 隔离目录只放入文件级复制的 `auth.json`（不读取/打印凭据内容）且不复制 `config.toml`，
/// 使 app-server 使用官方默认 OpenAI 提供商标识与当前登录会话；子进程先关闭退出、再清理临时目录。
pub(crate) fn fetch_openai_model_list_with(
    codex_home: &Path,
    codex_exe: &Path,
    temp_root: &Path,
) -> Option<Vec<MigrationModelOption>> {
    struct IsoHomeGuard(std::path::PathBuf);
    impl Drop for IsoHomeGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    std::fs::create_dir_all(temp_root).ok()?;
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let iso_path = temp_root.join(format!(
        "halcyon-mlist-{}-{nanos}-{seq}",
        std::process::id()
    ));
    std::fs::create_dir_all(&iso_path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&iso_path, std::fs::Permissions::from_mode(0o700));
    }
    let _guard = IsoHomeGuard(iso_path.clone());

    // 纯文件复制 auth.json（我们的进程不读取其字节、不记录内容），源文件只读不改。
    let src_auth = codex_home.join("auth.json");
    if src_auth.is_file() {
        let _ = std::fs::copy(&src_auth, iso_path.join("auth.json"));
    }
    let envs = vec![(
        "CODEX_HOME".to_string(),
        iso_path.to_string_lossy().into_owned(),
    )];
    // 立即执行闭包结束即 drop client（内部 kill + wait 子进程并关闭 stdout 读线程），
    // 随后外层 `_guard` 才删除隔离目录，保证 Windows 上无子进程 cwd 句柄占用。
    (|| {
        let mut client = crate::appserver::AppServerClient::spawn_with_args_timeout(
            codex_exe,
            &iso_path,
            &envs,
            crate::appserver::ISOLATED_DISABLE_ARGS,
            OPENAI_MODEL_LIST_TIMEOUT,
        )
        .ok()?;
        let res = client
            .request_with_timeout(
                "model/list",
                serde_json::json!({ "limit": 100 }),
                OPENAI_MODEL_LIST_TIMEOUT,
            )
            .ok()?;
        Some(openai_model_options_from_list_response(&res))
    })()
}

/// 读取 Codex 当前活跃目标 provider（供上层缺省目标参数时判断是否走官方 openai model/list）。
pub fn active_target_provider(codex_home: &Path) -> String {
    read_codex_target_config(codex_home).0
}

/// 按当前 Codex 活跃提供商解析默认迁移目标模型与候选列表（仅接受已配置 API Key 的入口 key 集合，不传递明文密钥）。
pub fn resolve_migration_target_options_with_keys(
    codex_home: &Path,
    resolved: &crate::config::ResolvedConfig,
    configured_keys: &std::collections::HashSet<String>,
) -> MigrationTargetOptions {
    let (target_provider, _) = read_codex_target_config(codex_home);
    resolve_migration_target_options_for_provider(
        codex_home,
        &target_provider,
        resolved,
        configured_keys,
    )
}

/// 按当前 Codex 活跃提供商解析默认迁移目标模型与候选列表（仅单测复用）。
#[cfg(test)]
fn resolve_migration_target_options(
    codex_home: &Path,
    resolved: &crate::config::ResolvedConfig,
    secrets: &crate::secrets::SecretsStore,
) -> MigrationTargetOptions {
    let configured_keys: std::collections::HashSet<String> = secrets
        .statuses()
        .into_iter()
        .filter(|(_, s)| s.configured)
        .map(|(k, _)| k)
        .collect();
    resolve_migration_target_options_with_keys(codex_home, resolved, &configured_keys)
}

#[cfg(test)]
mod target_options_tests {
    use super::*;
    use crate::config::{Config, EntryModel, ResolvedConfig, UpstreamEntry};
    use crate::secrets::SecretsStore;
    use crate::test_util::TempWorkDir;
    use std::collections::BTreeMap;

    fn sample_resolved(entries_spec: &[(&str, bool, &[&str])]) -> ResolvedConfig {
        let mut entries = BTreeMap::new();
        let mut entry_order = Vec::new();
        for (key, enabled, models) in entries_spec {
            entry_order.push((*key).to_string());
            entries.insert(
                (*key).to_string(),
                UpstreamEntry {
                    display_name: (*key).to_string(),
                    enabled: *enabled,
                    upstream: format!("https://{key}.example.invalid/v1"),
                    models: models
                        .iter()
                        .map(|m| EntryModel {
                            id: (*m).to_string(),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                },
            );
        }
        ResolvedConfig::try_from(Config {
            entries,
            entry_order,
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn halcyon_target_prefers_first_enabled_route_with_api_key() {
        let dir = TempWorkDir::new("mig-opt-key");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(dir.join("config.toml"), "model_provider = \"halcyon\"\n").unwrap();
        let resolved = sample_resolved(&[
            ("first", true, &["model-a"]),
            ("second", true, &["model-b", "model-c"]),
        ]);
        let mut secrets = SecretsStore::empty(dir.join("secrets.json"));
        secrets.set("second", "sk-synthetic-demo-0001").unwrap();

        let opts = resolve_migration_target_options(&dir, &resolved, &secrets);
        assert_eq!(opts.target_provider, "halcyon");
        assert_eq!(opts.default_model.as_deref(), Some("hcy-second/model-b"));
        assert_eq!(
            opts.candidate_models,
            vec![
                "hcy-first/model-a",
                "hcy-second/model-b",
                "hcy-second/model-c"
            ]
        );
        assert!(opts.missing_key_warning.is_none());
    }

    #[test]
    fn halcyon_target_without_keys_falls_back_with_warning() {
        let dir = TempWorkDir::new("mig-opt-nokey");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(dir.join("config.toml"), "model_provider = \"halcyon\"\n").unwrap();
        let resolved = sample_resolved(&[("alpha", true, &["m1"]), ("beta", true, &["m2"])]);
        let secrets = SecretsStore::empty(dir.join("secrets.json"));

        let opts = resolve_migration_target_options(&dir, &resolved, &secrets);
        assert_eq!(opts.default_model.as_deref(), Some("hcy-alpha/m1"));
        assert!(opts.missing_key_warning.is_some());
    }

    #[test]
    fn non_halcyon_target_reads_compatible_model_and_cache() {
        let dir = TempWorkDir::new("mig-opt-openai");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5"},{"slug":"gpt-5-mini"},{"slug":"hcy-bad/m"}]}"#,
        )
        .unwrap();
        let resolved = sample_resolved(&[]);
        let secrets = SecretsStore::empty(dir.join("secrets.json"));

        let opts = resolve_migration_target_options(&dir, &resolved, &secrets);
        assert_eq!(opts.target_provider, "openai");
        assert_eq!(opts.default_model.as_deref(), Some("gpt-5"));
        assert_eq!(opts.candidate_models, vec!["gpt-5", "gpt-5-mini"]);
        assert_eq!(
            opts.candidate_model_options,
            vec![
                MigrationModelOption {
                    id: "gpt-5".to_string(),
                    display_name: "gpt-5".to_string(),
                    group: None,
                    real_model: "gpt-5".to_string(),
                },
                MigrationModelOption {
                    id: "gpt-5-mini".to_string(),
                    display_name: "gpt-5-mini".to_string(),
                    group: None,
                    real_model: "gpt-5-mini".to_string(),
                },
            ]
        );
        assert!(opts.missing_key_warning.is_none());
    }

    #[test]
    fn halcyon_target_options_use_display_names_and_provider_groups() {
        let dir = TempWorkDir::new("mig-opt-groups");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(dir.join("config.toml"), "model_provider = \"halcyon\"\n").unwrap();
        let mut entries = BTreeMap::new();
        entries.insert(
            "k1".to_string(),
            UpstreamEntry {
                display_name: "  Kimi 主力  ".to_string(),
                enabled: true,
                upstream: "https://k1.example.invalid/v1".to_string(),
                models: vec![
                    EntryModel {
                        id: "m-custom".to_string(),
                        display_name: Some("  自定义模型名  ".to_string()),
                        ..Default::default()
                    },
                    EntryModel {
                        id: "m-plain".to_string(),
                        display_name: Some("   ".to_string()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        );
        entries.insert(
            "z1".to_string(),
            UpstreamEntry {
                display_name: "".to_string(),
                enabled: true,
                upstream: "https://z1.example.invalid/v1".to_string(),
                models: vec![EntryModel {
                    id: "glm-x".to_string(),
                    display_name: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let resolved = ResolvedConfig::try_from(Config {
            entries,
            entry_order: vec!["k1".to_string(), "z1".to_string()],
            ..Default::default()
        })
        .unwrap();
        let keys = std::collections::HashSet::from(["k1".to_string()]);
        let opts = resolve_migration_target_options_for_provider(&dir, "halcyon", &resolved, &keys);
        assert_eq!(
            opts.candidate_model_options,
            vec![
                MigrationModelOption {
                    id: "hcy-k1/m-custom".to_string(),
                    display_name: "自定义模型名".to_string(),
                    group: Some("Kimi 主力".to_string()),
                    real_model: "m-custom".to_string(),
                },
                MigrationModelOption {
                    id: "hcy-k1/m-plain".to_string(),
                    display_name: "m-plain".to_string(),
                    group: Some("Kimi 主力".to_string()),
                    real_model: "m-plain".to_string(),
                },
                MigrationModelOption {
                    id: "hcy-z1/glm-x".to_string(),
                    display_name: "glm-x".to_string(),
                    group: Some("z1".to_string()),
                    real_model: "glm-x".to_string(),
                },
            ]
        );
    }

    #[test]
    fn non_halcyon_target_rejects_hcy_model_and_degrades_on_bad_cache() {
        let dir = TempWorkDir::new("mig-opt-badcache");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "model_provider = \"custom\"\nmodel = \"hcy-alpha/m1\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("models_cache.json"), "{not-valid-json").unwrap();
        let resolved = sample_resolved(&[]);
        let secrets = SecretsStore::empty(dir.join("secrets.json"));

        let opts = resolve_migration_target_options(&dir, &resolved, &secrets);
        assert_eq!(opts.target_provider, "custom");
        assert_eq!(opts.default_model, None);
        assert!(opts.candidate_models.is_empty());

        // 缺失 cache 文件同样安全降级
        std::fs::remove_file(dir.join("models_cache.json")).unwrap();
        let opts2 = resolve_migration_target_options(&dir, &resolved, &secrets);
        assert_eq!(opts2.default_model, None);
        assert!(opts2.candidate_models.is_empty());
    }

    #[test]
    fn list_registered_providers_includes_openai_halcyon_and_custom_tables() {
        let dir = TempWorkDir::new("reg-providers");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            r#"
model_provider = "halcyon"
model = "hcy-demo/m1"

[model_providers.halcyon]
name = "Codex Switch"
base_url = "http://127.0.0.1:8788/v1"

[model_providers.relay_x]
name = "Relay X"
base_url = "https://relay.example.invalid/v1"
"#,
        )
        .unwrap();
        let (active, model, list) = list_registered_providers(&dir);
        assert_eq!(active, "halcyon");
        assert_eq!(model.as_deref(), Some("hcy-demo/m1"));
        let ids: Vec<&str> = list.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["openai", "halcyon", "relay_x"]);
        assert!(list.iter().find(|p| p.id == "halcyon").unwrap().is_active);
        assert!(!list.iter().find(|p| p.id == "openai").unwrap().is_active);

        // 显式查询 openai 目标（即便全局活跃是 halcyon），回退到 models_cache.json
        std::fs::write(
            dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5"},{"slug":"gpt-5-mini"}]}"#,
        )
        .unwrap();
        let keys = std::collections::HashSet::new();
        let resolved = sample_resolved(&[("demo", true, &["m1"])]);
        let openai_opts =
            resolve_migration_target_options_for_provider(&dir, "openai", &resolved, &keys);
        assert_eq!(openai_opts.target_provider, "openai");
        assert_eq!(openai_opts.default_model.as_deref(), Some("gpt-5"));
        assert_eq!(openai_opts.candidate_models, vec!["gpt-5", "gpt-5-mini"]);

        let custom_opts =
            resolve_migration_target_options_for_provider(&dir, "relay_x", &resolved, &keys);
        assert_eq!(custom_opts.default_model, None);
        assert!(custom_opts.candidate_models.is_empty());
    }

    #[test]
    fn binding_and_preview_reject_db_archived_thread_in_sessions() {
        let dir = TempWorkDir::new("mig-archived");
        let sessions = crate::codex_paths::sessions_dir(&dir);
        std::fs::create_dir_all(&sessions).unwrap();
        let tid = uuid::Uuid::new_v4().to_string();
        let shard = sessions.join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        std::fs::write(
            &shard,
            format!(
                "{}\n",
                serde_json::json!({"type": "session_meta", "payload": {"id": tid, "model_provider": "custom"}})
            ),
        )
        .unwrap();
        let db = rusqlite::Connection::open(crate::codex_paths::state_db_path(&dir)).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                rollout_path TEXT,
                model_provider TEXT,
                model TEXT,
                cwd TEXT,
                thread_source TEXT,
                archived INTEGER
            );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, 'custom', 'old', 'project', 'user', 1)",
            rusqlite::params![tid, shard.to_string_lossy()],
        )
        .unwrap();
        let info = ModelInfo {
            default_provider: "openai".to_string(),
            default_model: "gpt-5".to_string(),
            available_models: std::collections::HashSet::from(["gpt-5".to_string()]),
        };
        let err = preview(&dir, &tid, &info)
            .err()
            .expect("已归档任务应被拦截");
        assert!(err.contains("已归档"), "unexpected error: {err}");
    }
    fn ml_opt(id: &str, disp: &str, real: &str) -> MigrationModelOption {
        MigrationModelOption {
            id: id.to_string(),
            display_name: disp.to_string(),
            group: None,
            real_model: real.to_string(),
        }
    }

    #[test]
    fn openai_injected_model_list_primary_and_config_priority() {
        let dir = TempWorkDir::new("mig-ml-inject");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(
            dir.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-cache"}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"gpt-cfg\"\n",
        )
        .unwrap();
        let resolved = sample_resolved(&[]);
        let keys = std::collections::HashSet::new();
        let server_list = vec![
            ml_opt("gpt-a", "GPT A", "gpt-a"),
            ml_opt("gpt-cfg", "GPT Cfg Nice", "gpt-cfg"),
            ml_opt("gpt-b", "GPT B", "gpt-b"),
        ];
        let opts = resolve_migration_target_options_for_provider_with_models(
            &dir,
            "openai",
            &resolved,
            &keys,
            Some(server_list.clone()),
        );
        assert_eq!(opts.default_model.as_deref(), Some("gpt-cfg"));
        assert_eq!(
            opts.candidate_models,
            vec!["gpt-cfg", "gpt-a", "gpt-b"],
            "openai 候选优先使用 model/list 注入结果，不再优先 models_cache"
        );
        assert_eq!(opts.candidate_model_options[0].display_name, "GPT Cfg Nice");
        assert_eq!(opts.candidate_model_options[0].real_model, "gpt-cfg");

        std::fs::write(dir.join("config.toml"), "model_provider = \"openai\"\n").unwrap();
        let opts_no_cfg = resolve_migration_target_options_for_provider_with_models(
            &dir,
            "openai",
            &resolved,
            &keys,
            Some(server_list.clone()),
        );
        assert_eq!(
            opts_no_cfg.default_model.as_deref(),
            Some("gpt-a"),
            "无 config_model 取 model/list 首个"
        );
        assert_eq!(
            opts_no_cfg.candidate_models,
            vec!["gpt-a", "gpt-cfg", "gpt-b"]
        );

        std::fs::write(
            dir.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"default\"\n",
        )
        .unwrap();
        let opts_default_cfg = resolve_migration_target_options_for_provider_with_models(
            &dir,
            "openai",
            &resolved,
            &keys,
            Some(server_list),
        );
        assert_eq!(
            opts_default_cfg.default_model.as_deref(),
            Some("gpt-a"),
            "default 字符串不得作为默认模型"
        );
        assert!(!opts_default_cfg
            .candidate_models
            .iter()
            .any(|m| m == "default"));
    }

    #[test]
    fn openai_fallback_excludes_default_and_inserts_config_when_empty() {
        let dir = TempWorkDir::new("mig-ml-fallback");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(
            dir.join("models_cache.json"),
            r#"{"models":[{"slug":"default"},{"slug":"gpt-5"}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"default\"\n",
        )
        .unwrap();
        for injected in [None, Some(Vec::new())] {
            let opts = build_openai_target_options(&dir, Some("default".to_string()), injected);
            assert_eq!(opts.default_model.as_deref(), Some("gpt-5"));
            assert_eq!(
                opts.candidate_models,
                vec!["gpt-5"],
                "回退候选也不得含 default 别名"
            );
        }

        let dir2 = TempWorkDir::new("mig-ml-empty-cfg");
        std::fs::create_dir_all(&*dir2).unwrap();
        let empty_injected =
            build_openai_target_options(&dir2, Some("gpt-cfg-x".to_string()), Some(Vec::new()));
        assert_eq!(
            empty_injected.default_model.as_deref(),
            Some("gpt-cfg-x"),
            "接口空列表但有 config_model 时仍插入为默认候选"
        );
        assert_eq!(empty_injected.candidate_models, vec!["gpt-cfg-x"]);
    }

    #[test]
    fn custom_and_halcyon_with_models_zero_change() {
        let dir = TempWorkDir::new("mig-custom-unchanged");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "model_provider = \"relay_x\"\nmodel = \"relay-m\"\n",
        )
        .unwrap();
        let resolved = sample_resolved(&[("demo", true, &["m1"])]);
        let keys = std::collections::HashSet::new();
        for tp in ["relay_x", "halcyon"] {
            let orig = resolve_migration_target_options_for_provider(&dir, tp, &resolved, &keys);
            let with_models = resolve_migration_target_options_for_provider_with_models(
                &dir,
                tp,
                &resolved,
                &keys,
                Some(vec![ml_opt("gpt-srv", "GPT Srv", "gpt-srv")]),
            );
            assert_eq!(
                orig, with_models,
                "非 openai 目标分支与 openai 注入互不干扰"
            );
        }
    }
    fn compile_ml_mock_app_server(build_dir: &Path) -> PathBuf {
        let src = r##"use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

fn str_field(line: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let start = line.find(&pat)? + pat.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn id_field(line: &str) -> u64 {
    if let Some(idx) = line.rfind("\"id\":") {
        let rest = &line[idx + 5..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(v) = digits.parse() { return v; }
    }
    1
}

fn log_event(dir: &Path, text: &str) {
    let p = dir.join("mock-events.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{text}");
        let _ = f.flush();
    }
}

fn main() {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().to_path_buf();
    let home = std::env::var("CODEX_HOME").unwrap_or_default();
    let auth_exists = PathBuf::from(&home).join("auth.json").is_file();
    let stdin = io::stdin();
    let mut out = io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() { continue; }
        let method = str_field(&line, "method").unwrap_or_default();
        let id = id_field(&line);
        match method.as_str() {
            "initialize" => {
                log_event(&dir, &format!("init pid={} codex_home={} auth_exists={}", std::process::id(), home, auth_exists));
                let _ = writeln!(out, "{{\"id\":{id},\"result\":{{}}}}");
                let _ = out.flush();
            }
            "model/list" => {
                log_event(&dir, &format!("model/list pid={} codex_home={} auth_exists={} req={}", std::process::id(), home, auth_exists, line));
                let mode = fs::read_to_string(dir.join("mode.txt")).unwrap_or_default();
                let mode = mode.trim();
                match mode {
                    "ok" => {
                        let _ = writeln!(out, "{{\"id\":{id},\"result\":{{\"data\":[{{\"id\":\"m-alpha\",\"model\":\"m-alpha\",\"displayName\":\"Model Alpha\",\"isDefault\":true,\"hidden\":false}},{{\"id\":\"m-hidden\",\"model\":\"m-hidden\",\"displayName\":\"Hidden Model\",\"hidden\":true}},{{\"id\":\"default\",\"model\":\"m-beta\",\"displayName\":\"Model Beta Alias\",\"hidden\":false}}],\"nextCursor\":null}}}}");
                    }
                    "empty" => {
                        let _ = writeln!(out, "{{\"id\":{id},\"result\":{{\"data\":[],\"nextCursor\":null}}}}");
                    }
                    "error" => {
                        let _ = writeln!(out, "{{\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"mock model/list failure\"}}}}");
                    }
                    "exit" => {
                        std::process::exit(7);
                    }
                    _ => {
                        let _ = writeln!(out, "{{\"id\":{id},\"result\":{{\"data\":[]}}}}");
                    }
                }
                let _ = out.flush();
            }
            _ => {
                if line.contains("\"id\":") {
                    let _ = writeln!(out, "{{\"id\":{id},\"result\":{{}}}}");
                    let _ = out.flush();
                }
            }
        }
    }
}
"##;
        let src_path = build_dir.join("mock_ml_as.rs");
        std::fs::write(&src_path, src).unwrap();
        let exe_path = build_dir.join(format!("mock-ml-codex{}", std::env::consts::EXE_SUFFIX));
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
        let out = std::process::Command::new(rustc)
            .args(["--edition=2021"])
            .arg(&src_path)
            .arg("-o")
            .arg(&exe_path)
            .output()
            .expect("启动 rustc 编译本地 mock app-server 失败");
        assert!(
            out.status.success(),
            "编译 mock app-server 失败: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        exe_path
    }

    #[test]
    fn openai_appserver_stdio_mock_fetch_cleanup_and_fallback_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let mock_dir = tmp.path().join("mock");
        std::fs::create_dir_all(&mock_dir).unwrap();
        let mock_exe = compile_ml_mock_app_server(&mock_dir);

        let user_home = tmp.path().join("user_home");
        std::fs::create_dir_all(&user_home).unwrap();
        std::fs::write(
            user_home.join("auth.json"),
            b"{\"dummy\":\"synthetic-auth\"}",
        )
        .unwrap();
        std::fs::write(
            user_home.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"m-beta\"\n",
        )
        .unwrap();
        std::fs::write(
            user_home.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-cache-fallback"}]}"#,
        )
        .unwrap();
        let iso_root = tmp.path().join("iso_root");
        std::fs::create_dir_all(&iso_root).unwrap();

        let assert_iso_clean = |label: &str| {
            let n = std::fs::read_dir(&iso_root).unwrap().count();
            assert_eq!(
                n, 0,
                "{label}: 隔离 CODEX_HOME 用毕必须清理且无子进程残留占用"
            );
        };

        // 1) 正常 model/list：验证方法/参数、元数据映射、隔离 CODEX_HOME、auth.json 复制与清理、默认选中。
        std::fs::write(mock_dir.join("mode.txt"), "ok").unwrap();
        let fetched_ok = fetch_openai_model_list_with(&user_home, &mock_exe, &iso_root);
        assert!(fetched_ok.is_some(), "mock model/list 正常响应应返回候选");
        let list_opts = fetched_ok.unwrap();
        assert_iso_clean("ok");
        let ids: Vec<&str> = list_opts.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["m-alpha", "m-beta"],
            "映射 id 且排除 hidden 与 default 别名"
        );
        assert_eq!(list_opts[0].display_name, "Model Alpha");
        assert_eq!(list_opts[1].display_name, "Model Beta Alias");
        assert_eq!(list_opts[1].real_model, "m-beta");
        assert!(list_opts
            .iter()
            .all(|o| o.real_model != "default" && o.id != "default"));

        let log1 = std::fs::read_to_string(mock_dir.join("mock-events.log")).unwrap();
        let list_lines: Vec<&str> = log1
            .lines()
            .filter(|l| l.starts_with("model/list "))
            .collect();
        assert_eq!(list_lines.len(), 1, "成功拉取只调用一次 model/list");
        let l0 = list_lines[0];
        assert!(
            l0.contains("\"method\":\"model/list\""),
            "方法名为 model/list：{l0}"
        );
        assert!(l0.contains("\"limit\":100"), "params 带 limit=100：{l0}");
        assert!(
            l0.contains("auth_exists=true"),
            "隔离目录内应有复制的 auth.json 供官方登录环境使用"
        );
        let logged_home = l0
            .split(" codex_home=")
            .nth(1)
            .unwrap()
            .split(" auth_exists=")
            .next()
            .unwrap();
        assert_ne!(
            logged_home,
            user_home.to_string_lossy(),
            "子进程 CODEX_HOME 必须是隔离目录而非用户真实目录"
        );
        assert!(
            user_home.join("auth.json").is_file(),
            "原 auth.json 不被改动"
        );

        let resolved = sample_resolved(&[]);
        let keys = std::collections::HashSet::new();
        let injected_opts = resolve_migration_target_options_for_provider_with_models(
            &user_home,
            "openai",
            &resolved,
            &keys,
            Some(list_opts),
        );
        assert_eq!(
            injected_opts.default_model.as_deref(),
            Some("m-beta"),
            "config_model m-beta 优先且默认选中"
        );
        assert_eq!(injected_opts.candidate_models, vec!["m-beta", "m-alpha"]);
        assert_eq!(
            injected_opts.candidate_model_options[0].display_name,
            "Model Beta Alias"
        );

        // 2) 空列表：回退 models_cache + config_model。
        std::fs::write(mock_dir.join("mode.txt"), "empty").unwrap();
        let fetched_empty = fetch_openai_model_list_with(&user_home, &mock_exe, &iso_root);
        assert_eq!(fetched_empty, Some(Vec::new()));
        assert_iso_clean("empty");
        let empty_opts = resolve_migration_target_options_for_provider_with_models(
            &user_home,
            "openai",
            &resolved,
            &keys,
            fetched_empty,
        );
        assert_eq!(empty_opts.default_model.as_deref(), Some("m-beta"));
        assert_eq!(
            empty_opts.candidate_models,
            vec!["m-beta", "gpt-cache-fallback"]
        );

        // 3) RPC 错误与 4) 进程立即退出：有界返回 None、隔离目录清理并回退。
        for mode in ["error", "exit"] {
            std::fs::write(mock_dir.join("mode.txt"), mode).unwrap();
            let fetched_err = fetch_openai_model_list_with(&user_home, &mock_exe, &iso_root);
            assert_eq!(
                fetched_err, None,
                "{mode} 模式接口失败应返回 None 供上层回退"
            );
            assert_iso_clean(mode);
            let fb = resolve_migration_target_options_for_provider_with_models(
                &user_home,
                "openai",
                &resolved,
                &keys,
                fetched_err,
            );
            assert_eq!(
                fb.candidate_models,
                vec!["m-beta", "gpt-cache-fallback"],
                "{mode} 失败回退不丢模型"
            );
        }
    }
    #[test]
    fn openai_model_list_parser_maps_and_rejects_default_alias() {
        let result = serde_json::json!({
            "data": [
                {"id": "m1", "model": "real-m1", "displayName": "M One", "hidden": false},
                {"id": "m-h", "model": "m-h", "displayName": "Hidden", "hidden": true},
                {"id": "default", "model": "real-d", "displayName": "Default", "isDefault": true},
                {"id": "m2", "model": "default", "displayName": "Model Default"},
                {"id": "default", "model": "default", "displayName": "Both"},
                {"id": "m4", "model": "m4"},
                {"model": "m5", "displayName": "Only Model"},
                {"id": "m1", "model": "m1-dup", "displayName": "Dup"}
            ],
            "nextCursor": null
        });
        let opts = openai_model_options_from_list_response(&result);
        assert_eq!(
            opts,
            vec![
                ml_opt("m1", "M One", "real-m1"),
                ml_opt("real-d", "Default", "real-d"),
                ml_opt("m2", "Model Default", "m2"),
                ml_opt("m4", "m4", "m4"),
                ml_opt("m5", "Only Model", "m5"),
            ]
        );
        assert!(opts.iter().all(|o| o.group.is_none()));
        assert_eq!(
            openai_model_options_from_list_response(&serde_json::json!({})),
            Vec::new()
        );
        assert_eq!(
            openai_model_options_from_list_response(&serde_json::json!({"data": "bad"})),
            Vec::new()
        );
    }

    #[test]
    #[ignore = "需要本机捆绑 codex.exe；仅隔离 CODEX_HOME 只读 model/list，不访问推理或真实任务"]
    fn real_bundled_appserver_model_list_isolated_readonly() {
        let Some(codex_exe) = crate::appserver::default_install_root()
            .and_then(|root| crate::appserver::find_codex_exe(&root))
        else {
            eprintln!("skip: bundled codex.exe not found");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let source_home = tmp.path().join("source_home");
        std::fs::create_dir_all(&source_home).unwrap();
        let iso_root = tmp.path().join("iso_root");
        std::fs::create_dir_all(&iso_root).unwrap();

        let opts = fetch_openai_model_list_with(&source_home, &codex_exe, &iso_root);
        assert!(opts.is_some(), "真实捆绑 codex.exe 的 model/list 应成功");
        let opts = opts.unwrap();
        assert!(!opts.is_empty(), "model/list 返回非空 picker 模型列表");
        for o in &opts {
            assert!(!o.id.is_empty() && o.id != "default");
            assert!(!o.real_model.is_empty() && o.real_model != "default");
            assert!(!o.display_name.is_empty());
            assert!(o.group.is_none());
        }
        assert_eq!(
            std::fs::read_dir(&iso_root).unwrap().count(),
            0,
            "真实子进程关闭后隔离 CODEX_HOME 完全清理"
        );
        assert_eq!(
            std::fs::read_dir(&source_home).unwrap().count(),
            0,
            "源目录完全不写入"
        );
        let via_prod_entry = fetch_openai_model_list_options(&source_home);
        assert!(
            via_prod_entry.as_ref().is_some_and(|v| !v.is_empty()),
            "生产公开入口 fetch_openai_model_list_options 定位捆绑 exe 并拉取成功"
        );
        eprintln!(
            "real model/list ok: count={}, first_ids={:?}",
            opts.len(),
            opts.iter()
                .take(3)
                .map(|o| o.id.as_str())
                .collect::<Vec<_>>()
        );
    }
}
