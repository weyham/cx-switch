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
        let mut candidate_models = read_models_cache_candidates(codex_home, "openai");
        let default_model = config_model
            .filter(|m| crate::config::is_provider_model_compatible("openai", m))
            .or_else(|| candidate_models.first().cloned());
        if let Some(ref model) = default_model {
            if !candidate_models.iter().any(|c| c == model) {
                candidate_models.insert(0, model.clone());
            }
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
        return MigrationTargetOptions {
            target_provider,
            default_model,
            candidate_models,
            candidate_model_options,
            missing_key_warning: None,
            source_note,
        };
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
}
