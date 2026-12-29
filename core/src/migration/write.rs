use super::is_network_path;
use crate::migration_history::{plan_append, MAX_LINE};
use crate::model_repair::GUARDIAN_REVIEW_SOURCE;
use crate::rewrite::ModelInfo;
use rusqlite::{
    backup::{Backup, StepResult},
    params, Connection, OpenFlags, TransactionBehavior,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

const DB_ERROR: &str = "无法确认或更新受支持的任务索引";
const CHANGED: &str = "迁移期间任务状态发生变化";
const FILE_ERROR: &str = "无法校验或更新活动分片";
const SETTINGS: &str = "任务索引与活动设置不一致或格式未知";
const BACKUP_ERROR: &str = "无法创建或验证一致的相邻备份";
const GUARD_ERROR: &str = "迁移条件已改变，操作中止";
const PENDING: &str = "发现未完成的任务迁移，请使用相邻备份核对恢复后再试";
const MAX_FILE: u64 = crate::codex_paths::MAX_SHARD_BYTES;
const MARKER: &str = "state_5.halcyon-migration.pending";
static MIGRATION: Mutex<()> = Mutex::new(());

type Outcome<T> = Result<T, String>;

#[derive(Debug, PartialEq, Eq)]
struct Row {
    path: String,
    provider: String,
    model: String,
    cwd: String,
    effort: Option<String>,
    project: Option<String>,
    source: Option<String>,
    archived: bool,
}

fn read_row(db: &Connection, id: &str) -> Outcome<Row> {
    db.query_row(
        "SELECT rollout_path, model_provider, model, cwd, reasoning_effort,
                project_id, thread_source, archived FROM threads WHERE id = ?1",
        [id],
        |row| {
            Ok(Row {
                path: row.get(0)?,
                provider: row.get(1)?,
                model: row.get(2)?,
                cwd: row.get(3)?,
                effort: row.get(4)?,
                project: row.get(5)?,
                source: row.get(6)?,
                archived: row.get(7)?,
            })
        },
    )
    .map_err(|_| DB_ERROR.into())
}

fn allow(guard: &dyn Fn() -> bool) -> Outcome<()> {
    if guard() {
        Ok(())
    } else {
        Err(GUARD_ERROR.into())
    }
}

fn source_db(home: &Path) -> Outcome<PathBuf> {
    // 只写已识别的 state_5。如果有更新格式的索引，禁止退回旧库。
    for entry in fs::read_dir(home).map_err(|_| DB_ERROR)? {
        let entry = entry.map_err(|_| DB_ERROR)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name
            .strip_prefix("state_")
            .and_then(|s| s.strip_suffix(".sqlite"))
            .and_then(|s| s.parse::<u32>().ok())
            .is_some_and(|version| version > 5)
        {
            return Err(DB_ERROR.into());
        }
    }
    let path = home.join("state_5.sqlite");
    if path.canonicalize().map_err(|_| DB_ERROR)? != path || !path.is_file() {
        return Err(DB_ERROR.into());
    }
    Ok(path)
}

fn open_db(path: &Path, mode: OpenFlags) -> Outcome<Connection> {
    let conn = Connection::open_with_flags(path, mode).map_err(|_| DB_ERROR)?;
    conn.busy_timeout(Duration::ZERO).map_err(|_| DB_ERROR)?;
    Ok(conn)
}

fn active_path(root: &Path, row: &Row) -> Outcome<PathBuf> {
    if row.archived || row.source.as_deref() == Some(GUARDIAN_REVIEW_SOURCE) {
        return Err("归档或自动审查任务不能迁移".into());
    }
    super::resolve_active_shard_path(root, Path::new(&row.path)).map_err(|_| FILE_ERROR.into())
}

fn stamp(path: &Path) -> Outcome<(u64, SystemTime)> {
    let meta = path.metadata().map_err(|_| FILE_ERROR)?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_FILE {
        return Err(FILE_ERROR.into());
    }
    Ok((meta.len(), meta.modified().map_err(|_| FILE_ERROR)?))
}

fn cwd_path(cwd: &str) -> Outcome<Option<PathBuf>> {
    let path = Path::new(cwd);
    if !path.is_absolute()
        || is_network_path(path)
        || path.components().any(|c| c == Component::ParentDir)
    {
        return Err(SETTINGS.into());
    }
    match path.canonicalize() {
        Ok(canonical) if canonical.is_dir() && !is_network_path(&canonical) => Ok(Some(canonical)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err(SETTINGS.into()),
    }
}

fn clean_local_path_string(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
    }
    #[cfg(not(windows))]
    {
        raw.into_owned()
    }
}

/// 只读提取任务的父任务链（attached_thread_parent_id 或 source JSON 子代理父任务），防环。
fn parent_chain_ids(home: &Path, start_id: &str) -> Vec<String> {
    let sessions = crate::codex_paths::sessions_dir(home);
    let Some((conn, cols)) = crate::model_repair::open_state_db(&sessions) else {
        return Vec::new();
    };
    let attached_col = if cols.contains("attached_thread_parent_id") {
        "attached_thread_parent_id"
    } else {
        "NULL"
    };
    let source_col = if cols.contains("source") {
        "source"
    } else {
        "NULL"
    };
    let sql = format!("SELECT {attached_col}, {source_col} FROM threads WHERE id = ?1");
    let mut chain = Vec::new();
    let mut current = start_id.to_owned();
    let mut seen = std::collections::HashSet::from([current.clone()]);
    for _ in 0..8 {
        let row: rusqlite::Result<(Option<String>, Option<String>)> =
            conn.query_row(&sql, [&current], |r| Ok((r.get(0)?, r.get(1)?)));
        let Ok((attached, source)) = row else { break };
        let next = attached
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                source
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .and_then(|v| {
                        v.pointer("/subagent/thread_spawn/parent_thread_id")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
            });
        match next {
            Some(n) if seen.insert(n.clone()) => {
                chain.push(n.clone());
                current = n;
            }
            _ => break,
        }
    }
    chain
}

fn mapped_cwd(home: &Path, id: &str, row: &Row) -> Outcome<String> {
    const MAPPING: &str = "目录已失效，无法确认唯一的项目根目录";
    let local = crate::global_state::load_local_projects(home).ok_or(MAPPING)?;
    let assignments = crate::global_state::load_thread_project_assignments(home).ok_or(MAPPING)?;
    let own_assigned = assignments[id]["projectId"].as_str();

    let project_id = if let Some(assigned) = own_assigned {
        if row
            .project
            .as_deref()
            .is_some_and(|project| project != assigned)
        {
            return Err(MAPPING.into());
        }
        assigned.to_string()
    } else if let Some(pid) = row
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        // 自身无 assignment 时可用 state_5 project_id，再退父任务明确归属。
        pid.to_string()
    } else {
        parent_chain_ids(home, id)
            .into_iter()
            .find_map(|ancestor| {
                assignments[ancestor]["projectId"]
                    .as_str()
                    .map(str::to_string)
            })
            .ok_or(MAPPING)?
    };

    let mut projects: Box<dyn Iterator<Item = &Value>> = match &local {
        Value::Object(objects) => Box::new(objects.values()),
        Value::Array(list) => Box::new(list.iter()),
        _ => return Err(MAPPING.into()),
    };
    let project = projects.find(|p| p["id"] == project_id).ok_or(MAPPING)?;
    if projects.any(|p| p["id"] == project_id) {
        return Err(MAPPING.into());
    }
    let roots = project["rootPaths"].as_array().ok_or(MAPPING)?;
    let existing: Vec<&str> = roots
        .iter()
        .filter_map(Value::as_str)
        .filter(|r| matches!(cwd_path(r), Ok(Some(_))))
        .collect();
    if existing.len() != 1 {
        return Err(MAPPING.into());
    }
    Ok(clean_local_path_string(Path::new(existing[0])))
}

#[derive(Default, Deserialize)]
struct EffortConfig {
    model_reasoning_effort: Option<String>,
}

#[derive(Deserialize)]
struct EffortSettings {
    #[serde(flatten)]
    base: EffortConfig,
    profile: Option<String>,
    #[serde(default)]
    profiles: HashMap<String, EffortConfig>,
}

fn target_effort(home: &Path, saved: Option<&str>) -> Outcome<Option<String>> {
    let path = home.join("config.toml");
    let text = fs::read_to_string(path).map_err(|_| SETTINGS)?;
    let config: EffortSettings =
        toml::from_str(text.trim_start_matches('\u{feff}')).map_err(|_| SETTINGS)?;
    let effort = match config.profile.as_deref() {
        Some(profile) => config
            .profiles
            .get(profile)
            .ok_or(SETTINGS)?
            .model_reasoning_effort
            .as_deref()
            .or(config.base.model_reasoning_effort.as_deref()),
        None => config.base.model_reasoning_effort.as_deref(),
    }
    .or(saved);
    let normalized = effort.map(|value| value.trim().to_ascii_lowercase());
    if normalized
        .as_deref()
        .is_some_and(|value| !crate::reasoning::is_reasoning_level(value))
    {
        return Err(SETTINGS.into());
    }
    Ok(normalized)
}

fn optional_text(value: &Value) -> Outcome<Option<&str>> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(Some)
        .ok_or_else(|| SETTINGS.into())
}

// 已失效的本地路径无法 canonicalize，SQLite 和设置记录可能只相差 Windows 扩展前缀。
fn same_local_directory(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        fn resolve_missing(path: &str) -> Option<PathBuf> {
            let path = Path::new(path);
            if !path.is_absolute()
                || is_network_path(path)
                || path
                    .components()
                    .any(|component| component == Component::ParentDir)
            {
                return None;
            }
            // CI 和桌面端都可能通过 8.3 别名引用临时目录。
            // 仅解析仍存在的祖先，再拼回缺失的子路径。
            for ancestor in path.ancestors().skip(1) {
                match ancestor.canonicalize() {
                    Ok(resolved) if resolved.is_dir() && !is_network_path(&resolved) => {
                        return Some(resolved.join(path.strip_prefix(ancestor).ok()?));
                    }
                    Ok(_) => return None,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
            }
            None
        }
        let plain_a = a.strip_prefix(r"\\?\").unwrap_or(a);
        let plain_b = b.strip_prefix(r"\\?\").unwrap_or(b);
        if plain_a.eq_ignore_ascii_case(plain_b) {
            return true;
        }
        let (Some(left), Some(right)) = (resolve_missing(a), resolve_missing(b)) else {
            return false;
        };
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn target_settings(
    home: &Path,
    id: &str,
    row: &Row,
    settings: &mut Value,
    info: &ModelInfo,
) -> Outcome<(String, Option<String>)> {
    if settings["model_provider_id"] != row.provider
        || settings["model"] != row.model
        || !settings
            .get("approval_policy")
            .is_some_and(|v| !v.is_null())
        || !settings
            .get("approvals_reviewer")
            .is_some_and(|v| !v.is_null())
        || !(settings["permission_profile"].is_object() || settings["sandbox_policy"].is_object())
    {
        return Err(SETTINGS.into());
    }
    let old_cwd = settings["cwd"].as_str().ok_or(SETTINGS)?.to_owned();
    let db_dir = cwd_path(&row.cwd)?;
    let active_dir = cwd_path(&old_cwd)?;
    let cwd = match (db_dir, active_dir) {
        (Some(left), Some(right)) if left == right => old_cwd.clone(),
        (None, None) if same_local_directory(&row.cwd, &old_cwd) => mapped_cwd(home, id, row)?,
        _ => return Err(SETTINGS.into()),
    };
    let saved_effort = optional_text(&settings["reasoning_effort"])?;
    if saved_effort != row.effort.as_deref() {
        return Err(SETTINGS.into());
    }
    let effort = target_effort(home, saved_effort)?;
    if cwd != old_cwd {
        if let Some(roots) = settings
            .get_mut("runtime_workspace_roots")
            .filter(|roots| !roots.is_null())
        {
            let arr = roots.as_array_mut().ok_or(SETTINGS)?;
            let mut next_roots = Vec::with_capacity(arr.len());
            for root in std::mem::take(arr) {
                let old = root.as_str().ok_or(SETTINGS)?;
                if same_local_directory(old, &old_cwd) {
                    next_roots.push(json!(cwd));
                } else if cwd_path(old)?.is_some() {
                    next_roots.push(root);
                }
            }
            if !next_roots.iter().any(|r| r.as_str() == Some(cwd.as_str())) {
                next_roots.insert(0, json!(cwd));
            }
            *arr = next_roots;
        }
        // 拒绝隐含在权限或环境描述里的旧路径，避免猜测权限映射。
        if cwd_path(&old_cwd)?.is_none()
            && ["permission_profile", "sandbox_policy", "environments"]
                .iter()
                .any(|key| references_path(settings.get(key), &old_cwd))
        {
            return Err(SETTINGS.into());
        }
    }
    let collaboration = settings
        .pointer_mut("/collaboration_mode/settings")
        .and_then(Value::as_object_mut)
        .ok_or(SETTINGS)?;
    if collaboration.get("model").and_then(Value::as_str) != Some(row.model.as_str()) {
        return Err(SETTINGS.into());
    }
    collaboration.insert("model".into(), json!(info.default_model));
    collaboration.insert("reasoning_effort".into(), json!(effort));
    settings["cwd"] = json!(cwd);
    settings["model"] = json!(info.default_model);
    settings["model_provider_id"] = json!(info.default_provider);
    settings["reasoning_effort"] = json!(effort);
    // 服务等级是上游专属的配置，保留旧快照中的完整历史，目标快照使用提供商默认值。
    settings
        .as_object_mut()
        .ok_or(SETTINGS)?
        .remove("service_tier");
    Ok((if cwd == old_cwd { row.cwd.clone() } else { cwd }, effort))
}

fn references_path(value: Option<&Value>, path: &str) -> bool {
    match value {
        Some(Value::String(value)) => {
            #[cfg(windows)]
            let (value, path) = (
                value.strip_prefix(r"\\?\").unwrap_or(value),
                path.strip_prefix(r"\\?\").unwrap_or(path),
            );
            let Some(prefix) = value.get(..path.len()) else {
                return false;
            };
            same_local_directory(prefix, path)
                && (value.len() == path.len() || value[path.len()..].starts_with(['\\', '/']))
        }
        Some(Value::Array(values)) => values
            .iter()
            .any(|value| references_path(Some(value), path)),
        Some(Value::Object(values)) => values
            .values()
            .any(|value| references_path(Some(value), path)),
        _ => false,
    }
}

fn encode_tail(
    plan: crate::migration_history::AppendPlan,
    id: &str,
    target_model: &str,
) -> Outcome<Vec<u8>> {
    let ts = jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let mut ordinal = plan.next_ordinal;
    let mut tail = Vec::new();
    if let Some(mut checkpoint) = plan.checkpoint {
        if let Some(pts) = checkpoint
            .get_mut("resume_metadata")
            .and_then(Value::as_object_mut)
            .and_then(|rm| rm.get_mut("previous_turn_settings"))
            .and_then(Value::as_object_mut)
        {
            pts.insert("model".to_owned(), Value::String(target_model.to_owned()));
        }
        // 不设快速恢复窗口编号，使 Codex 保留完整元数据扫描。
        let mut record = json!({"type": "compacted", "ordinal": ordinal, "timestamp": ts});
        record["payload"] = checkpoint;
        serde_json::to_writer(&mut tail, &record).map_err(|_| FILE_ERROR)?;
        tail.push(b'\n');
        if tail.len() as u64 > MAX_LINE {
            return Err("迁移检查点超过可安全回放的单条记录上限".into());
        }
        ordinal = ordinal.checked_add(1).ok_or(FILE_ERROR)?;
    }
    let before = tail.len();
    serde_json::to_writer(&mut tail, &json!({
        "type": "event_msg", "ordinal": ordinal, "timestamp": ts,
        "payload": {"type": "thread_settings_applied", "thread_id": id, "thread_settings": plan.settings}
    })).map_err(|_| FILE_ERROR)?;
    tail.push(b'\n');
    if (tail.len() - before) as u64 > MAX_LINE {
        return Err(FILE_ERROR.into());
    }
    Ok(tail)
}

fn create_new(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn open_rollout_writer(path: &Path, append: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    if append {
        options.append(true);
    } else {
        options.write(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    options.open(path)
}

#[cfg(unix)]
fn sync_parent(path: &Path) -> io::Result<()> {
    File::open(
        path.parent()
            .ok_or_else(|| io::Error::other("missing directory"))?,
    )?
    .sync_all()
}

#[cfg(not(unix))]
fn sync_parent(_: &Path) -> io::Result<()> {
    Ok(())
}

fn sibling_backup(path: &Path, stamp: &str) -> Outcome<PathBuf> {
    let mut name = path.file_name().ok_or(BACKUP_ERROR)?.to_os_string();
    name.push(format!(".bak-migration-{stamp}"));
    Ok(path.with_file_name(name))
}

fn staged_backup(path: &Path) -> Outcome<PathBuf> {
    let mut name = path.file_name().ok_or(BACKUP_ERROR)?.to_os_string();
    name.push(".partial");
    Ok(path.with_file_name(name))
}

fn publish_backup(staged: &Path, verified: &Path) -> Outcome<()> {
    fs::rename(staged, verified)
        .and_then(|()| sync_parent(verified))
        .map_err(|_| BACKUP_ERROR.into())
}

fn copy_digest(mut input: impl Read, mut output: impl Write) -> io::Result<(u64, [u8; 32])> {
    let mut block = [0; 64 * 1024];
    let mut hash = Sha256::new();
    let mut total = 0;
    loop {
        let n = input.read(&mut block)?;
        if n == 0 {
            return Ok((total, hash.finalize().into()));
        }
        output.write_all(&block[..n])?;
        hash.update(&block[..n]);
        total += n as u64;
    }
}

fn backup_rollout(path: &Path, backup: &Path, len: u64) -> Outcome<[u8; 32]> {
    let source = File::open(path).map_err(|_| BACKUP_ERROR)?;
    let staged = staged_backup(backup)?;
    let mut destination = create_new(&staged).map_err(|_| BACKUP_ERROR)?;
    let original = copy_digest(source.take(len + 1), &mut destination).map_err(|_| BACKUP_ERROR)?;
    destination.sync_all().map_err(|_| BACKUP_ERROR)?;
    drop(destination);
    let verifier = File::open(&staged).map_err(|_| BACKUP_ERROR)?;
    let verified = copy_digest(verifier.take(len + 1), io::sink()).map_err(|_| BACKUP_ERROR)?;
    if original != verified || original.0 != len {
        return Err(BACKUP_ERROR.into());
    }
    publish_backup(&staged, backup)?;
    Ok(original.1)
}

fn backup_index(
    db_path: &Path,
    backup: &Path,
    id: &str,
    baseline: &Row,
    guard: &dyn Fn() -> bool,
) -> Outcome<()> {
    // 使用同一个数据库的独立读连接，从 WAL 内看见一致提交。外层 IMMEDIATE 保持写占用。
    let source = open_db(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let staged = staged_backup(backup)?;
    drop(create_new(&staged).map_err(|_| BACKUP_ERROR)?);
    let mut destination = open_db(&staged, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    {
        let operation = Backup::new(&source, &mut destination).map_err(|_| BACKUP_ERROR)?;
        loop {
            allow(guard)?;
            match operation.step(4096).map_err(|_| BACKUP_ERROR)? {
                StepResult::Done => break,
                StepResult::More => {}
                _ => return Err(BACKUP_ERROR.into()),
            }
        }
    }
    // 保证备份可由单个 SQLite 文件恢复，不依赖临时文件名的 WAL。
    let mode: String = destination
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .map_err(|_| BACKUP_ERROR)?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(BACKUP_ERROR.into());
    }
    if read_row(&destination, id)? != *baseline {
        return Err(BACKUP_ERROR.into());
    }
    destination.close().map_err(|_| BACKUP_ERROR)?;
    OpenOptions::new()
        .write(true)
        .open(&staged)
        .and_then(|file| file.sync_all())
        .map_err(|_| BACKUP_ERROR)?;
    publish_backup(&staged, backup)?;
    Ok(())
}

fn restore_prefix(
    file: &mut File,
    len: u64,
    original: [u8; 32],
    tail: &[u8],
    guard: &dyn Fn() -> bool,
) -> Outcome<()> {
    let size = file.metadata().map_err(|_| PENDING)?.len();
    let appended = size
        .checked_sub(len)
        .filter(|n| *n <= tail.len() as u64)
        .ok_or(PENDING)?;
    file.seek(SeekFrom::Start(0)).map_err(|_| PENDING)?;
    let verified = copy_digest((&mut *file).take(len), io::sink()).map_err(|_| PENDING)?;
    if verified != (len, original) {
        return Err(PENDING.into());
    }
    let mut block = [0; 64 * 1024];
    let mut offset = 0;
    while offset < appended as usize {
        let n = block.len().min(appended as usize - offset);
        file.read_exact(&mut block[..n]).map_err(|_| PENDING)?;
        if block[..n] != tail[offset..offset + n] {
            return Err(PENDING.into());
        }
        offset += n;
    }
    if appended > 0 {
        if !guard() || file.metadata().map_err(|_| PENDING)?.len() != size {
            return Err(PENDING.into());
        }
        file.set_len(len)
            .and_then(|_| file.sync_all())
            .map_err(|_| PENDING)?;
    }
    Ok(())
}

fn clear_marker(path: &Path) -> Outcome<()> {
    fs::remove_file(path)
        .and_then(|()| sync_parent(path))
        .map_err(|_| PENDING.into())
}

/// 无法确认标记状态时也禁止后续会话写入。
pub fn has_pending_migration(home: &Path) -> bool {
    !matches!(home.join(MARKER).symlink_metadata(),
        Err(error) if error.kind() == io::ErrorKind::NotFound)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    BeforeAppend,
    AfterAppend,
    BeforeCommit,
}

/// 批次级共享的 `state_5.sqlite` 一致性快照（避免批量修复/迁移重复拷贝全库）。
pub struct BatchSnapshot {
    db_path: PathBuf,
    backup_path: PathBuf,
    nonce: String,
}

impl BatchSnapshot {
    pub fn backup_path(&self) -> &Path {
        &self.backup_path
    }
}

/// 同提供商模型修复快路径结果：成功直写 / 跳过 / 自动回退 `app-server`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastRepairOutcome {
    Done(Vec<String>),
    Fallback(String),
    Skipped(String),
}

/// 在批次开始时为受支持的 `state_5.sqlite` 创建唯一一次一致性快照备份。
pub fn create_state_db_snapshot(home: &Path, guard: &dyn Fn() -> bool) -> Outcome<BatchSnapshot> {
    allow(guard)?;
    let home = home.canonicalize().map_err(|_| FILE_ERROR)?;
    if has_pending_migration(&home) {
        return Err(PENDING.into());
    }
    let db_path = source_db(&home)?;
    let nonce = format!(
        "batch-{}-{}",
        jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .strftime("%Y%m%dT%H%M%S%.3fZ"),
        uuid::Uuid::new_v4()
    );
    let backup_path = sibling_backup(&db_path, &nonce)?;
    let source = open_db(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let staged = staged_backup(&backup_path)?;
    drop(create_new(&staged).map_err(|_| BACKUP_ERROR)?);
    let mut destination = open_db(&staged, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    {
        let operation = Backup::new(&source, &mut destination).map_err(|_| BACKUP_ERROR)?;
        loop {
            allow(guard)?;
            match operation.step(4096).map_err(|_| BACKUP_ERROR)? {
                StepResult::Done => break,
                StepResult::More => {}
                _ => return Err(BACKUP_ERROR.into()),
            }
        }
    }
    let mode: String = destination
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .map_err(|_| BACKUP_ERROR)?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(BACKUP_ERROR.into());
    }
    destination.close().map_err(|_| BACKUP_ERROR)?;
    OpenOptions::new()
        .write(true)
        .open(&staged)
        .and_then(|file| file.sync_all())
        .map_err(|_| BACKUP_ERROR)?;
    publish_backup(&staged, &backup_path)?;
    Ok(BatchSnapshot {
        db_path,
        backup_path,
        nonce,
    })
}

/// 对指定会话执行一次显式迁移。失败的自动回滚不可验证时，持久标记阻止重复写入。
pub fn migrate(
    home: &Path,
    thread_id: &str,
    source_provider: &str,
    info: &ModelInfo,
    guard: &dyn Fn() -> bool,
) -> Outcome<Vec<String>> {
    execute(home, thread_id, source_provider, info, guard, None, &|_| {
        Ok(())
    })
}

/// 执行一次显式迁移，允许复用批次级 `state_5.sqlite` 一致性快照（每任务仍保留独立分片备份与回滚）。
pub fn migrate_with_snapshot(
    home: &Path,
    thread_id: &str,
    source_provider: &str,
    info: &ModelInfo,
    guard: &dyn Fn() -> bool,
    shared_snapshot: Option<&BatchSnapshot>,
) -> Outcome<Vec<String>> {
    execute(
        home,
        thread_id,
        source_provider,
        info,
        guard,
        shared_snapshot,
        &|_| Ok(()),
    )
}

struct FastPlan {
    active_bytes: u64,
    active_sha256: [u8; 32],
    next_ordinal: u64,
    settings: Value,
    guardian_review: bool,
}

fn scan_fast_repair_plan(path: &Path, id: &str, baseline: &Row) -> Result<FastPlan, String> {
    use std::io::BufRead;
    let file = File::open(path).map_err(|_| "活动分片不可读")?;
    let stream: Box<dyn Read> = if crate::repair::is_compressed_shard(path) {
        let mut decoder =
            zstd::stream::read::Decoder::new(file).map_err(|_| "无法初始化压缩分片解压器")?;
        decoder
            .window_log_max(crate::codex_paths::ZSTD_WINDOW_LOG_MAX)
            .map_err(|_| "无法配置压缩分片解压窗口")?;
        Box::new(decoder)
    } else {
        Box::new(file)
    };
    let mut reader = io::BufReader::new(stream);
    let mut line = Vec::new();
    let mut digest = Sha256::new();
    let mut total = 0u64;
    let mut max_ordinal: Option<u64> = None;
    let mut ends_with_newline = false;
    let mut matched_meta = false;
    let mut guardian_review = false;
    let mut settings: Option<Value> = None;

    loop {
        line.clear();
        let max_left = MAX_FILE.checked_sub(total).ok_or("活动分片超过安全上限")?;
        let limit = max_left.min(MAX_LINE);
        let n = (&mut reader)
            .take(limit + 1)
            .read_until(b'\n', &mut line)
            .map_err(|_| "读取或解压活动分片失败")? as u64;
        if n == 0 {
            break;
        }
        if n > limit {
            return Err("活动分片超过快路径资源上限".into());
        }
        let first = total == 0;
        total += n;
        ends_with_newline = line.ends_with(b"\n");
        digest.update(&line);
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if first {
            let meta_id = record["payload"]
                .get("id")
                .or_else(|| record["payload"].get("session_id"))
                .and_then(Value::as_str);
            if record["type"] != "session_meta" || meta_id != Some(id) {
                return Err("无法确认活动分片归属".into());
            }
            guardian_review = crate::model_repair::is_guardian_review_payload(&record["payload"]);
            matched_meta = true;
        }
        if let Some(ord) = record.get("ordinal").and_then(Value::as_u64) {
            max_ordinal = Some(max_ordinal.map_or(ord, |last| last.max(ord)));
        }
        if record["type"] == "event_msg" && record["payload"]["type"] == "thread_settings_applied" {
            let ts_ok = record
                .get("timestamp")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.contains('[') && s.parse::<jiff::Timestamp>().is_ok());
            let payload = &record["payload"];
            if ts_ok
                && (payload["thread_id"].is_null() || payload["thread_id"] == id)
                && payload["thread_settings"].is_object()
            {
                settings = Some(payload["thread_settings"].clone());
            } else {
                settings = None;
            }
        }
    }
    if !matched_meta || total == 0 {
        return Err("活动分片为空或缺少 session_meta".into());
    }
    if !ends_with_newline {
        return Err("活动分片末尾缺少换行符".into());
    }
    let next_ordinal = max_ordinal
        .and_then(|o| o.checked_add(1))
        .ok_or("活动分片缺少有效 ordinal")?;
    let settings = settings.ok_or("缺少受支持的 thread_settings_applied 模板")?;
    if settings["model_provider_id"] != baseline.provider
        || settings["model"] != baseline.model
        || !settings
            .get("approval_policy")
            .is_some_and(|v| !v.is_null())
        || !settings
            .get("approvals_reviewer")
            .is_some_and(|v| !v.is_null())
        || !(settings["permission_profile"].is_object() || settings["sandbox_policy"].is_object())
        || settings
            .pointer("/collaboration_mode/settings/model")
            .and_then(Value::as_str)
            != Some(baseline.model.as_str())
    {
        return Err("活动设置模板与索引不一致或缺少必需字段".into());
    }
    Ok(FastPlan {
        active_bytes: total,
        active_sha256: digest.finalize().into(),
        next_ordinal,
        settings,
        guardian_review,
    })
}

/// 同提供商模型修复「直写快路径」：仅追加官方格式 `thread_settings_applied` 并更新 `threads.model`。
///
/// 遇未知 schema、非叶子压缩分片、绑定不一致、缺模板字段等情况返回 `Fallback(reason)`，
/// 由调用方平滑回退到 `app-server` `thread/resume` 官方路径。
pub fn fast_repair_model(
    home: &Path,
    thread_id: &str,
    info: &ModelInfo,
    guard: &dyn Fn() -> bool,
    shared_snapshot: Option<&BatchSnapshot>,
) -> Outcome<FastRepairOutcome> {
    fast_repair_model_inner(
        home,
        thread_id,
        Some(info),
        None,
        guard,
        shared_snapshot,
        &|_| Ok(()),
    )
}

/// 独立工作目录修复：保留任务当前的 provider/model，只更新 cwd。
pub fn fast_repair_cwd(
    home: &Path,
    thread_id: &str,
    target_cwd: &Path,
    guard: &dyn Fn() -> bool,
    shared_snapshot: Option<&BatchSnapshot>,
) -> Outcome<FastRepairOutcome> {
    let sessions_root = crate::codex_paths::sessions_dir(home);
    let (conn, _) = crate::model_repair::open_state_db(&sessions_root)
        .ok_or_else(|| "无法只读打开任务索引".to_string())?;
    let (provider, model) = conn
        .query_row(
            "SELECT model_provider, model FROM threads WHERE id = ?1",
            [thread_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .map_err(|_| "索引中未找到任务记录".to_string())?;
    let info = ModelInfo {
        default_provider: provider,
        default_model: model.clone(),
        available_models: [model].into_iter().collect(),
    };
    fast_repair_model_inner(
        home,
        thread_id,
        Some(&info),
        Some(target_cwd),
        guard,
        shared_snapshot,
        &|_| Ok(()),
    )
}

fn fast_repair_model_inner(
    home: &Path,
    thread_id: &str,
    info: Option<&ModelInfo>,
    target_cwd: Option<&Path>,
    guard: &dyn Fn() -> bool,
    shared_snapshot: Option<&BatchSnapshot>,
    inject: &dyn Fn(Step) -> Outcome<()>,
) -> Outcome<FastRepairOutcome> {
    let _serial = MIGRATION.try_lock().map_err(|_| "已有任务迁移正在执行")?;
    allow(guard)?;
    if info.is_some_and(|info| {
        info.default_model.trim().is_empty() || info.default_provider.trim().is_empty()
    }) {
        return Ok(FastRepairOutcome::Fallback("目标模型配置为空".into()));
    }
    if info.is_none() && target_cwd.is_none() {
        return Ok(FastRepairOutcome::Fallback("修复目标为空".into()));
    }
    if let Some(target) = target_cwd {
        if !target.is_absolute() || is_network_path(target) || !target.is_dir() {
            return Ok(FastRepairOutcome::Fallback(
                "目标工作目录不存在或不可用".into(),
            ));
        }
    }
    let Ok(id) = uuid::Uuid::parse_str(thread_id).map(|u| u.to_string()) else {
        return Ok(FastRepairOutcome::Fallback("非 UUID 任务标识".into()));
    };
    let Ok(home) = home.canonicalize() else {
        return Ok(FastRepairOutcome::Fallback("无法解析 Codex 主目录".into()));
    };
    let root = crate::codex_paths::sessions_dir(&home);
    if root.canonicalize().ok().as_ref() != Some(&root) || is_network_path(&root) {
        return Ok(FastRepairOutcome::Fallback("会话目录不可用".into()));
    }
    let marker = home.join(MARKER);
    if has_pending_migration(&home) {
        return Err(PENDING.into());
    }
    let Ok(db_path) = source_db(&home) else {
        return Ok(FastRepairOutcome::Fallback(
            "未知或不支持的 state DB schema".into(),
        ));
    };
    let Ok(read_only) = open_db(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Ok(FastRepairOutcome::Fallback(
            "无法只读打开 state_5.sqlite".into(),
        ));
    };
    let Ok(baseline) = read_row(&read_only, &id) else {
        return Ok(FastRepairOutcome::Fallback("索引中未找到任务记录".into()));
    };
    drop(read_only);
    let derived_info;
    let info = match info {
        Some(info) => info,
        None => {
            derived_info = ModelInfo {
                default_provider: baseline.provider.clone(),
                default_model: baseline.model.clone(),
                available_models: [baseline.model.clone()].into_iter().collect(),
            };
            &derived_info
        }
    };
    if baseline.archived || baseline.source.as_deref() == Some(GUARDIAN_REVIEW_SOURCE) {
        return Ok(FastRepairOutcome::Skipped(
            "归档或自动审查任务跳过修复".into(),
        ));
    }
    if baseline.provider != info.default_provider {
        return Ok(FastRepairOutcome::Skipped(
            "提供商不一致，需要单独迁移。未切换模型".into(),
        ));
    }
    if baseline.model == info.default_model && target_cwd.is_none() {
        return Ok(FastRepairOutcome::Done(vec![format!(
            "模型：已是目标模型 {}（路径：fast）",
            info.default_model
        )]));
    }
    let Ok(path) = active_path(&root, &baseline) else {
        return Ok(FastRepairOutcome::Fallback(
            "活动分片路径不可用或不支持".into(),
        ));
    };
    let compressed = crate::repair::is_compressed_shard(&path);
    if compressed {
        match crate::migration_history::has_child_referencing(&root, &id, &path) {
            Ok(false) => {}
            Ok(true) => {
                return Ok(FastRepairOutcome::Fallback(
                    "压缩活动分片被子分片引用".into(),
                ));
            }
            Err(_) => {
                return Ok(FastRepairOutcome::Fallback(
                    "无法确认压缩分片血缘安全性".into(),
                ));
            }
        }
    }
    let Ok(stamp_before) = stamp(&path) else {
        return Ok(FastRepairOutcome::Fallback("无法读取活动分片状态".into()));
    };
    let mut plan = match scan_fast_repair_plan(&path, &id, &baseline) {
        Ok(p) => p,
        Err(reason) => return Ok(FastRepairOutcome::Fallback(reason)),
    };
    if plan.guardian_review {
        return Ok(FastRepairOutcome::Skipped(
            "归档或自动审查任务跳过修复".into(),
        ));
    }
    if stamp(&path).ok() != Some(stamp_before) {
        return Err(CHANGED.into());
    }

    plan.settings["model"] = json!(info.default_model);
    let target_cwd_string = target_cwd.map(clean_local_path_string);
    if let Some(cwd) = target_cwd_string.as_deref() {
        if same_local_directory(&baseline.cwd, cwd) {
            return Ok(FastRepairOutcome::Skipped("工作目录已是目标目录".into()));
        }
        plan.settings["cwd"] = json!(cwd);
        if let Some(roots) = plan
            .settings
            .get_mut("runtime_workspace_roots")
            .and_then(Value::as_array_mut)
        {
            for root in roots.iter_mut() {
                if root
                    .as_str()
                    .is_some_and(|old| same_local_directory(old, &baseline.cwd))
                {
                    *root = json!(cwd);
                }
            }
        }
    }
    if let Some(collab) = plan
        .settings
        .pointer_mut("/collaboration_mode/settings")
        .and_then(Value::as_object_mut)
    {
        collab.insert("model".into(), json!(info.default_model));
    }
    let ts = jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let mut tail = Vec::new();
    serde_json::to_writer(
        &mut tail,
        &json!({
            "type": "event_msg",
            "ordinal": plan.next_ordinal,
            "timestamp": ts,
            "payload": {
                "type": "thread_settings_applied",
                "thread_id": id,
                "thread_settings": plan.settings,
            }
        }),
    )
    .map_err(|_| FILE_ERROR)?;
    tail.push(b'\n');
    if tail.len() as u64 > MAX_LINE
        || plan
            .active_bytes
            .checked_add(tail.len() as u64)
            .is_none_or(|n| n > MAX_FILE)
    {
        return Ok(FastRepairOutcome::Fallback("追加记录超过安全上限".into()));
    }
    let append_bytes = if compressed {
        zstd::stream::encode_all(tail.as_slice(), 3).map_err(|_| FILE_ERROR)?
    } else {
        tail
    };
    if stamp_before
        .0
        .checked_add(append_bytes.len() as u64)
        .is_none_or(|n| n > MAX_FILE)
    {
        return Ok(FastRepairOutcome::Fallback("分片大小超过安全上限".into()));
    }

    allow(guard)?;
    let mut db = open_db(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.pragma_update(None, "synchronous", "FULL")
        .map_err(|_| DB_ERROR)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| DB_ERROR)?;
    if read_row(&tx, &id)? != baseline || stamp(&path)? != stamp_before {
        return Err(CHANGED.into());
    }
    if has_pending_migration(&home) {
        return Err(PENDING.into());
    }
    let mut file = open_rollout_writer(&path, true).map_err(|_| FILE_ERROR)?;

    let reuse_snapshot =
        shared_snapshot.filter(|s| s.db_path == db_path && s.backup_path.is_file());
    let nonce = format!(
        "fast-{}-{}",
        jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .strftime("%Y%m%dT%H%M%S%.3fZ"),
        uuid::Uuid::new_v4()
    );
    let snapshot_label = if let Some(s) = reuse_snapshot {
        s.nonce.clone()
    } else {
        let index_backup = sibling_backup(&db_path, &nonce)?;
        backup_index(&db_path, &index_backup, &id, &baseline, guard)?;
        nonce.clone()
    };
    let rollout_backup = sibling_backup(&path, &nonce)?;
    allow(guard)?;
    let original = backup_rollout(&path, &rollout_backup, stamp_before.0)?;
    let decompressed_sha256 = if compressed {
        verify_compressed_backup_digest(&rollout_backup, plan.active_bytes)?
    } else {
        original
    };
    if decompressed_sha256 != plan.active_sha256 {
        return Err(CHANGED.into());
    }
    allow(guard)?;
    if active_path(&root, &baseline)? != path || stamp(&path)? != stamp_before {
        return Err(CHANGED.into());
    }
    if !compressed {
        file.seek(SeekFrom::End(-1)).map_err(|_| FILE_ERROR)?;
        let mut last = [0];
        file.read_exact(&mut last).map_err(|_| FILE_ERROR)?;
        if last[0] != b'\n' || file.stream_position().map_err(|_| FILE_ERROR)? != stamp_before.0 {
            return Err(FILE_ERROR.into());
        }
    }
    let mut journal = create_new(&marker).map_err(|_| PENDING)?;
    serde_json::to_writer(
        &mut journal,
        &json!({
            "version": 1,
            "kind": if target_cwd.is_some() { "cwd_repair" } else { "fast_model_repair" },
            "state": "pending",
            "backup_batch": nonce,
            "index_backup_batch": snapshot_label,
            "original_bytes": stamp_before.0,
            "original_sha256": hex::encode(original),
            "append_bytes": append_bytes.len(),
            "append_sha256": hex::encode(Sha256::digest(&append_bytes)),
        }),
    )
    .map_err(|_| PENDING)?;
    journal
        .sync_all()
        .and_then(|()| sync_parent(&marker))
        .map_err(|_| PENDING)?;
    drop(journal);

    let mut append_started = false;
    let execution = (|| -> Outcome<()> {
        allow(guard)?;
        inject(Step::BeforeAppend)?;
        if active_path(&root, &baseline)? != path || stamp(&path)? != stamp_before {
            return Err(CHANGED.into());
        }
        append_started = true;
        file.write_all(&append_bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| FILE_ERROR)?;
        inject(Step::AfterAppend)?;
        allow(guard)?;
        verify_append(&mut file, &path, stamp_before.0, &append_bytes)?;
        let changed = tx
            .execute(
                "UPDATE threads SET model = ?1, cwd = ?2 WHERE id = ?3",
                params![
                    info.default_model,
                    target_cwd_string.as_deref().unwrap_or(&baseline.cwd),
                    id
                ],
            )
            .map_err(|_| DB_ERROR)?;
        let updated = read_row(&tx, &id)?;
        let expected_cwd = target_cwd_string.unwrap_or_else(|| baseline.cwd.clone());
        if changed != 1
            || updated.model != info.default_model
            || updated.provider != baseline.provider
            || updated.path != baseline.path
            || updated.cwd != expected_cwd
            || updated.effort != baseline.effort
            || updated.archived != baseline.archived
        {
            return Err(DB_ERROR.into());
        }
        inject(Step::BeforeCommit)?;
        allow(guard)?;
        tx.commit().map_err(|_| DB_ERROR.into())
    })();
    drop(file);

    if let Err(error) = execution {
        if append_started {
            if !guard() || path.canonicalize().map_err(|_| PENDING)? != path {
                return Err(PENDING.into());
            }
            let rollback_lock = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| PENDING)?;
            if read_row(&rollback_lock, &id).map_err(|_| PENDING)? != baseline
                || active_path(&root, &baseline).map_err(|_| PENDING)? != path
            {
                return Err(PENDING.into());
            }
            let mut rollback_file = open_rollout_writer(&path, false).map_err(|_| PENDING)?;
            restore_prefix(
                &mut rollback_file,
                stamp_before.0,
                original,
                &append_bytes,
                guard,
            )?;
            rollback_lock.rollback().map_err(|_| PENDING)?;
            clear_marker(&marker)?;
        } else {
            clear_marker(&marker)?;
        }
        return Err(error);
    }
    clear_marker(&marker)?;
    let message = if let Some(cwd) = target_cwd {
        format!("工作目录：已更新为 {}（路径：fast）", cwd.display())
    } else {
        format!("模型：已切换为 {}（路径：fast）", info.default_model)
    };
    Ok(FastRepairOutcome::Done(vec![message]))
}

struct Prepared {
    home: PathBuf,
    root: PathBuf,
    id: String,
    marker: PathBuf,
    db_path: PathBuf,
    baseline: Row,
    path: PathBuf,
    compressed: bool,
    stamp_before: (u64, SystemTime),
    cwd: String,
    effort: Option<String>,
    omitted: usize,
    active_sha256: [u8; 32],
    active_bytes: u64,
    append_bytes: Vec<u8>,
}

pub(super) fn validate_plan(home: &Path, id: &str, source: &str, info: &ModelInfo) -> Outcome<()> {
    prepare(home, id, source, info).map(|_| ())
}

fn prepare(home: &Path, id: &str, source: &str, info: &ModelInfo) -> Outcome<Option<Prepared>> {
    let target = &info.default_provider;
    if !crate::config::is_supported_migration_pair(source, target.as_str())
        || info.default_model.trim().is_empty()
        || !info.available_models.contains(&info.default_model)
    {
        return Err("源提供商与目标提供商须非空且不同，且需切换到已识别的目标模型".into());
    }
    let id = uuid::Uuid::parse_str(id)
        .map_err(|_| "任务标识无效")?
        .to_string();
    let home = home.canonicalize().map_err(|_| FILE_ERROR)?;
    let root = crate::codex_paths::sessions_dir(&home);
    if root.canonicalize().map_err(|_| FILE_ERROR)? != root || is_network_path(&root) {
        return Err(FILE_ERROR.into());
    }
    let marker = home.join(MARKER);
    if has_pending_migration(&home) {
        return Err(PENDING.into());
    }
    let db_path = source_db(&home)?;
    let read_only = open_db(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let baseline = read_row(&read_only, &id)?;
    drop(read_only);
    if baseline.provider != source && baseline.provider != *target {
        return Err(SETTINGS.into());
    }
    let path = active_path(&root, &baseline)?;
    let compressed = crate::repair::is_compressed_shard(&path);
    if compressed && crate::migration_history::has_child_referencing(&root, &id, &path)? {
        return Err("压缩活动分片仍被子分片引用，暂不支持安全改写".into());
    }
    let stamp_before = stamp(&path)?;
    let mut plan = plan_append(&root, &id, &path)?;
    if stamp(&path)? != stamp_before {
        return Err(CHANGED.into());
    }
    if !plan.active_ends_with_newline {
        return Err(FILE_ERROR.into());
    }
    let (cwd, effort) = target_settings(&home, &id, &baseline, &mut plan.settings, info)?;
    if baseline.provider == *target {
        if baseline.model == info.default_model && baseline.cwd == cwd && baseline.effort == effort
        {
            return Ok(None);
        }
        return Err(SETTINGS.into());
    }
    let omitted = plan.omitted;
    let active_sha256 = plan.active_sha256;
    let active_bytes = plan.active_bytes;
    let tail = encode_tail(plan, &id, &info.default_model)?;
    if active_bytes
        .checked_add(tail.len() as u64)
        .is_none_or(|n| n > MAX_FILE)
    {
        return Err("迁移后分片超过安全回放上限".into());
    }
    // 压缩活动分片以独立 zstd frame 追加：原压缩前缀与解压后字节偏移均保持不变，且可精确截断回滚。
    let append_bytes = if compressed {
        zstd::stream::encode_all(tail.as_slice(), 3).map_err(|_| FILE_ERROR)?
    } else {
        tail
    };
    if stamp_before
        .0
        .checked_add(append_bytes.len() as u64)
        .is_none_or(|n| n > MAX_FILE)
    {
        return Err("迁移后分片超过安全回放上限".into());
    }
    Ok(Some(Prepared {
        home,
        root,
        id,
        marker,
        db_path,
        baseline,
        path,
        compressed,
        stamp_before,
        cwd,
        effort,
        omitted,
        active_sha256,
        active_bytes,
        append_bytes,
    }))
}

fn verify_compressed_backup_digest(backup: &Path, expected_len: u64) -> Outcome<[u8; 32]> {
    let file = File::open(backup).map_err(|_| BACKUP_ERROR)?;
    let mut decoder = zstd::stream::read::Decoder::new(file).map_err(|_| BACKUP_ERROR)?;
    decoder
        .window_log_max(crate::codex_paths::ZSTD_WINDOW_LOG_MAX)
        .map_err(|_| BACKUP_ERROR)?;
    let (count, digest) =
        copy_digest(decoder.take(expected_len + 1), io::sink()).map_err(|_| BACKUP_ERROR)?;
    if count != expected_len {
        return Err(CHANGED.into());
    }
    Ok(digest)
}

fn execute(
    home: &Path,
    id: &str,
    source: &str,
    info: &ModelInfo,
    guard: &dyn Fn() -> bool,
    shared_snapshot: Option<&BatchSnapshot>,
    inject: &dyn Fn(Step) -> Outcome<()>,
) -> Outcome<Vec<String>> {
    let _serial = MIGRATION.try_lock().map_err(|_| "已有任务迁移正在执行")?;
    allow(guard)?;
    let target = &info.default_provider;
    let Some(Prepared {
        home,
        root,
        id,
        marker,
        db_path,
        baseline,
        path,
        compressed,
        stamp_before,
        cwd,
        effort,
        omitted,
        active_sha256,
        active_bytes,
        append_bytes,
    }) = prepare(home, id, source, info)?
    else {
        return Ok(vec!["任务已使用目标提供商和模型".into()]);
    };

    allow(guard)?;
    let mut db = open_db(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.pragma_update(None, "synchronous", "FULL")
        .map_err(|_| DB_ERROR)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| DB_ERROR)?;
    if read_row(&tx, &id)? != baseline || stamp(&path)? != stamp_before {
        return Err(CHANGED.into());
    }
    if has_pending_migration(&home) {
        return Err(PENDING.into());
    }
    let mut file = open_rollout_writer(&path, true).map_err(|_| FILE_ERROR)?;

    let reuse_snapshot =
        shared_snapshot.filter(|s| s.db_path == db_path && s.backup_path.is_file());
    let nonce = format!(
        "{}-{}",
        jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .strftime("%Y%m%dT%H%M%S%.3fZ"),
        uuid::Uuid::new_v4()
    );
    let snapshot_label = if let Some(s) = reuse_snapshot {
        s.nonce.clone()
    } else {
        let index_backup = sibling_backup(&db_path, &nonce)?;
        backup_index(&db_path, &index_backup, &id, &baseline, guard)?;
        nonce.clone()
    };
    let rollout_backup = sibling_backup(&path, &nonce)?;
    allow(guard)?;
    let original = backup_rollout(&path, &rollout_backup, stamp_before.0)?;
    let decompressed_sha256 = if compressed {
        verify_compressed_backup_digest(&rollout_backup, active_bytes)?
    } else {
        original
    };
    if decompressed_sha256 != active_sha256 {
        return Err(CHANGED.into());
    }
    allow(guard)?;
    if active_path(&root, &baseline)? != path || stamp(&path)? != stamp_before {
        return Err(CHANGED.into());
    }
    if !compressed {
        file.seek(SeekFrom::End(-1)).map_err(|_| FILE_ERROR)?;
        let mut last = [0];
        file.read_exact(&mut last).map_err(|_| FILE_ERROR)?;
        if last[0] != b'\n' || file.stream_position().map_err(|_| FILE_ERROR)? != stamp_before.0 {
            return Err(FILE_ERROR.into());
        }
    }
    let mut journal = create_new(&marker).map_err(|_| PENDING)?;
    // 日志只保存用于核对的长度、摘要和随机备份批次号。
    serde_json::to_writer(
        &mut journal,
        &json!({
        "version": 1, "state": "pending", "backup_batch": nonce, "index_backup_batch": snapshot_label, "original_bytes": stamp_before.0,
            "original_sha256": hex::encode(original),
            "append_bytes": append_bytes.len(), "append_sha256": hex::encode(Sha256::digest(&append_bytes))
        }),
    )
    .map_err(|_| PENDING)?;
    journal
        .sync_all()
        .and_then(|()| sync_parent(&marker))
        .map_err(|_| PENDING)?;
    drop(journal);

    let mut append_started = false;
    let execution = (|| -> Outcome<()> {
        allow(guard)?;
        inject(Step::BeforeAppend)?;
        if active_path(&root, &baseline)? != path || stamp(&path)? != stamp_before {
            return Err(CHANGED.into());
        }
        if target_effort(&home, baseline.effort.as_deref())? != effort
            || cwd_path(&cwd)?.is_none()
            || (cwd != baseline.cwd && mapped_cwd(&home, &id, &baseline)? != cwd)
        {
            return Err(CHANGED.into());
        }
        append_started = true;
        file.write_all(&append_bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| FILE_ERROR)?;
        inject(Step::AfterAppend)?;
        allow(guard)?;
        verify_append(&mut file, &path, stamp_before.0, &append_bytes)?;
        let changed = tx.execute(
            "UPDATE threads SET model_provider = ?1, model = ?2, cwd = ?3, reasoning_effort = ?4 WHERE id = ?5",
            params![target, info.default_model, cwd, effort, id],
        ).map_err(|_| DB_ERROR)?;
        let updated = read_row(&tx, &id)?;
        if changed != 1
            || updated.provider != *target
            || updated.model != info.default_model
            || updated.cwd != cwd
            || updated.effort != effort
            || updated.path != baseline.path
            || updated.project != baseline.project
            || updated.source != baseline.source
            || updated.archived != baseline.archived
        {
            return Err(DB_ERROR.into());
        }
        inject(Step::BeforeCommit)?;
        allow(guard)?;
        if target_effort(&home, baseline.effort.as_deref())? != effort {
            return Err(CHANGED.into());
        }
        tx.commit().map_err(|_| DB_ERROR.into())
    })();
    drop(file);

    if let Err(error) = execution {
        if append_started {
            if !guard() || path.canonicalize().map_err(|_| PENDING)? != path {
                return Err(PENDING.into());
            }
            let rollback_lock = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|_| PENDING)?;
            if read_row(&rollback_lock, &id).map_err(|_| PENDING)? != baseline
                || active_path(&root, &baseline).map_err(|_| PENDING)? != path
            {
                return Err(PENDING.into());
            }
            // Windows 追加访问权不能截断。重新用互斥写权限打开，并在截断前重新校验全部字节。
            let mut rollback_file = open_rollout_writer(&path, false).map_err(|_| PENDING)?;
            restore_prefix(
                &mut rollback_file,
                stamp_before.0,
                original,
                &append_bytes,
                guard,
            )?;
            rollback_lock.rollback().map_err(|_| PENDING)?;
            clear_marker(&marker)?;
        } else {
            clear_marker(&marker)?;
        }
        return Err(error);
    }
    clear_marker(&marker)?;
    let mut summary = vec!["提供商和模型已迁移，原任务及历史前缀已保留".into()];
    if omitted > 0 {
        summary.push(format!("已从新回放隔离 {omitted} 条推理或不完整工具记录"));
    }
    if baseline.cwd != cwd {
        summary.push("已按项目的唯一有效根目录恢复工作目录".into());
    }
    Ok(summary)
}

fn verify_append(file: &mut File, path: &Path, len: u64, tail: &[u8]) -> Outcome<()> {
    if path.canonicalize().map_err(|_| CHANGED)? != path
        || path.metadata().map_err(|_| CHANGED)?.len() != len + tail.len() as u64
        || file.metadata().map_err(|_| CHANGED)?.len() != len + tail.len() as u64
    {
        return Err(CHANGED.into());
    }
    file.seek(SeekFrom::Start(len)).map_err(|_| FILE_ERROR)?;
    let (count, digest) =
        copy_digest(file.take(tail.len() as u64), io::sink()).map_err(|_| FILE_ERROR)?;
    if count != tail.len() as u64 || digest != <[u8; 32]>::from(Sha256::digest(tail)) {
        return Err(CHANGED.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::MIGRATION_TEST_MUTEX as TEST_MIGRATION_SERIAL;

    use super::*;
    use std::cell::Cell;

    struct Fixture {
        home: tempfile::TempDir,
        id: String,
        path: PathBuf,
        info: ModelInfo,
        original: Vec<u8>,
    }

    fn fixture(source: &str, target: &str) -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("sessions");
        fs::create_dir(&root).unwrap();
        let cwd = home.path().join("project");
        fs::create_dir(&cwd).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let path = root.join(format!("rollout-{id}.jsonl"));
        let db = Connection::open(home.path().join("state_5.sqlite")).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, model_provider TEXT,
                model TEXT, cwd TEXT, reasoning_effort TEXT, project_id TEXT, thread_source TEXT, archived INTEGER);")
            .unwrap();
        db.execute("INSERT INTO threads VALUES (?1, ?2, ?3, 'source-model', ?4, 'low', 'project', 'user', 0)",
            params![id, path.to_str(), source, cwd.to_str()]).unwrap();
        let settings = json!({
            "model":"source-model", "model_provider_id":source, "cwd":cwd,
            "reasoning_effort":"low", "approval_policy":"never", "approvals_reviewer":"user",
            "permission_profile":{"type":"disabled"},
            "collaboration_mode":{"mode":"default","settings":{"model":"source-model","reasoning_effort":"low"}}
        });
        let content = "x".repeat(110 * 1024);
        let records = [
            (
                "session_meta",
                json!({"id":id,"model_provider":source}),
                Value::Null,
            ),
            (
                "response_item",
                json!({"type":"message","role":"user","content":[]}),
                Value::Null,
            ),
            (
                "compacted",
                json!({"message":"","replacement_history":[
                {"type":"message","role":"assistant","content":[]},
                {"type":"function_call","call_id":"pair","name":"example","arguments":"{}"},
                {"type":"reasoning","summary":[],"encrypted_content":"opaque"}
            ],"replacement_history_metadata":[{},{"retain_in_children":true},{}]}),
                Value::Null,
            ),
            (
                "response_item",
                json!({"type":"function_call_output","call_id":"pair","output":content}),
                json!({"retain_across_windows":true}),
            ),
            (
                "response_item",
                json!({"type":"function_call_output","call_id":"orphan","output":"isolated"}),
                Value::Null,
            ),
            (
                "response_item",
                json!({"type":"message","role":"developer","content":[]}),
                Value::Null,
            ),
            (
                "event_msg",
                json!({"type":"thread_settings_applied","thread_id":id,"thread_settings":settings}),
                Value::Null,
            ),
        ];
        let mut original = Vec::new();
        for (ordinal, (kind, payload, metadata)) in records.into_iter().enumerate() {
            serde_json::to_writer(
                &mut original,
                &json!({
                    "timestamp":"2025-01-01T00:00:00Z", "ordinal":ordinal, "type":kind,
                    "payload":payload, "metadata":metadata
                }),
            )
            .unwrap();
            original.push(b'\n');
        }
        fs::write(&path, &original).unwrap();
        fs::write(
            home.path().join("config.toml"),
            "model_reasoning_effort = 'high'\n",
        )
        .unwrap();
        let info = ModelInfo {
            default_provider: target.into(),
            default_model: "target-model".into(),
            available_models: ["target-model".into()].into_iter().collect(),
        };
        Fixture {
            home,
            id,
            path,
            info,
            original,
        }
    }

    impl Fixture {
        fn db(&self) -> Connection {
            Connection::open(self.home.path().join("state_5.sqlite")).unwrap()
        }

        fn run(&self, source: &str) -> Outcome<Vec<String>> {
            migrate(self.home.path(), &self.id, source, &self.info, &|| true)
        }

        fn marker(&self) -> PathBuf {
            self.home.path().join(MARKER)
        }
    }

    fn write_global_state_sqlite(home: &Path, projects: Value, assignments: Value) {
        let db = home.join(".codex-global-state.sqlite");
        let _ = fs::remove_file(&db);
        let conn = Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (
                scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
                PRIMARY KEY (scope, key)
            ) WITHOUT ROWID;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings VALUES ('global', 'local-projects', ?1)",
            [projects.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings VALUES ('global', 'thread-project-assignments', ?1)",
            [assignments.to_string()],
        )
        .unwrap();
    }

    fn exercise_queue(sample: &Fixture) {
        use crate::auto_repair::{AutoRepair, RepairCounts, RepairOutcome};
        let home = sample.home.path();
        let config = home.join("config.toml");
        let sessions = home.join("sessions");
        let mut queue = AutoRepair::load(home);
        fs::write(
            &config,
            "model='hcy-demo/source-model'\nmodel_provider='halcyon'\n",
        )
        .unwrap();
        write_global_state_sqlite(
            home,
            json!([{"id":"project","name":"demo","rootPaths":[home.join("project")]}]),
            json!({(sample.id.clone()):{"projectId":"project"}}),
        );
        assert_eq!(queue.queue.pending_count(), 0);
        fs::write(
            &config,
            "model='target-model'\nmodel_reasoning_effort='high'\n",
        )
        .unwrap();
        let target = ModelInfo::load(home).unwrap();
        // 提供商差异不再视为待修复项；独立「更改提供商」通过 enqueue_provider_change 入队。
        let tasks = crate::unified_scan::scan_all_with_options(home, &sessions, &target, false);
        assert!(tasks.is_empty(), "纯提供商差异不应混入修复扫描: {tasks:?}");
        let report = queue
            .enqueue_provider_change(
                home,
                std::slice::from_ref(&sample.id),
                &target.default_provider,
                &target.default_model,
            )
            .unwrap();
        assert_eq!(report.enqueued, 1, "{report:?}");
        assert!(!queue.queue.items[0].automatic);
        queue.save();
        let mut queue = AutoRepair::load(home);
        assert_eq!(
            queue.execute_with_probe(
                None,
                home,
                home,
                &mut |_, _, _, _, _| panic!("unexpected progress"),
                |_| true
            ),
            RepairCounts::default()
        );
        assert_eq!(queue.queue.pending_count(), 1);
        assert_eq!(fs::read(&sample.path).unwrap(), sample.original);
        let mut events = vec![];
        let started = std::time::Instant::now();
        let counts = queue.execute_with_probe(
            None,
            home,
            home,
            &mut |n, total, _, status, ms| events.push((n, total, status, ms)),
            |_| false,
        );
        let history = AutoRepair::load_history(home);
        assert_eq!(counts.done, 1, "{:?}", history);
        assert_eq!(history.len(), 1);
        assert!(history[0].kinds.migration);
        assert_eq!(
            events,
            vec![(1, 1, RepairOutcome::Done, history[0].elapsed_ms.unwrap())]
        );
        assert_eq!(AutoRepair::load(home).queue.pending_count(), 0);
        assert_eq!(
            read_row(&sample.db(), &sample.id).unwrap().provider,
            "openai"
        );
        assert!(fs::read(&sample.path)
            .unwrap()
            .starts_with(&sample.original));
        eprintln!(
            "queue migration input_bytes={} elapsed_ms={}",
            sample.original.len(),
            started.elapsed().as_millis()
        );
    }

    #[test]
    #[ignore = "单独运行大分片队列性能验收"]
    fn benchmark_offline_queue_migration() {
        let _serial = TEST_MIGRATION_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut sample = fixture("halcyon", "openai");
        let padding = "x".repeat(64 * 1024);
        for n in 7..1159 {
            let event = json!({"type":"event_msg","ordinal":n,
                "payload":{"type":"agent_message","message":padding}});
            serde_json::to_writer(&mut sample.original, &event).unwrap();
            sample.original.push(b'\n');
        }
        fs::write(&sample.path, &sample.original).unwrap();
        exercise_queue(&sample);
    }

    #[test]
    fn migration_writes_append_only_and_is_idempotent_in_both_directions() {
        let _serial = TEST_MIGRATION_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        exercise_queue(&fixture("halcyon", "openai"));
        exercise_compressed_active_shard();
        exercise_fast_repair_and_batch_snapshot();
        exercise_enqueue_provider_change();
        exercise_plan_b_checkpoint_migration();
        // 同一个进程的迁移测试顺序执行，避免生产互斥锁和普通测试调度竞争。
        for (source, target) in [("halcyon", "openai"), ("openai", "halcyon")] {
            let sample = fixture(source, target);
            let home = sample.home.path();
            let new_root = if source == "openai" {
                #[cfg(windows)]
                sample
                    .db()
                    .execute(
                        "UPDATE threads SET cwd=?1",
                        [home
                            .join("project")
                            .canonicalize()
                            .unwrap()
                            .to_str()
                            .unwrap()],
                    )
                    .unwrap();
                let moved = home.join("moved-project");
                fs::rename(home.join("project"), &moved).unwrap();
                write_global_state_sqlite(
                    home,
                    json!([{"id":"project","rootPaths":[moved]}]),
                    json!({(sample.id.clone()):{"projectId":"project"}}),
                );
                Some(moved)
            } else {
                None
            };
            sample.run(source).unwrap();
            let actual = fs::read(&sample.path).unwrap();
            assert!(actual.starts_with(&sample.original));
            let tail: Vec<Value> = actual[sample.original.len()..]
                .split(|b| *b == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::from_slice(line).unwrap())
                .collect();
            assert_eq!(tail.len(), 2);
            assert_eq!(tail[0]["ordinal"], 7);
            assert_eq!(tail[1]["ordinal"], 8);
            let payload = &tail[0]["payload"];
            let retained = payload["replacement_history"].as_array().unwrap();
            assert_eq!(retained.len(), 4);
            assert_eq!(retained[1]["call_id"], "pair");
            assert_eq!(retained[2]["output"].as_str().unwrap().len(), 110 * 1024);
            assert_eq!(
                payload["replacement_history_metadata"][1]["retain_in_children"],
                true
            );
            assert_eq!(
                payload["replacement_history_metadata"][2]["retain_across_windows"],
                true
            );
            let settings = &tail[1]["payload"]["thread_settings"];
            assert_eq!(settings["model_provider_id"], target);
            assert_eq!(
                settings["collaboration_mode"]["settings"]["reasoning_effort"],
                "high"
            );
            let row = read_row(&sample.db(), &sample.id).unwrap();
            assert_eq!(row.provider, target);
            assert_eq!(row.model, "target-model");
            assert_eq!(row.effort.as_deref(), Some("high"));
            assert_eq!(row.project.as_deref(), Some("project"));
            if let Some(new_root) = new_root {
                assert_eq!(Path::new(&row.cwd), new_root);
                assert_eq!(settings["cwd"], json!(new_root));
            }
            let backup_db = fs::read_dir(home)
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .find(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .contains(".sqlite.bak-migration-")
                })
                .unwrap();
            let backup =
                Connection::open_with_flags(backup_db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            assert_eq!(read_row(&backup, &sample.id).unwrap().provider, source);
            let rollout_backup = fs::read_dir(sample.path.parent().unwrap())
                .unwrap()
                .flatten()
                .find(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .contains(".jsonl.bak-migration-")
                })
                .unwrap();
            assert_eq!(fs::read(rollout_backup.path()).unwrap(), sample.original);
            assert!(!sample.marker().exists());
            sample.run(source).unwrap();
            assert_eq!(fs::read(&sample.path).unwrap(), actual);
            let report =
                crate::migration_history::inspect(&home.join("sessions"), &sample.id, &sample.path)
                    .unwrap();
            assert_eq!(report.complete_tool_pairs, 1);
            assert_eq!(report.messages, 2);
            assert_eq!(report.encrypted_reasoning, 0);
            assert_eq!(report.incomplete_tools, 0);
        }

        let failure = fixture("halcyon", "openai");
        let home = failure.home.path();
        for interrupted in [Step::BeforeAppend, Step::AfterAppend, Step::BeforeCommit] {
            let result = execute(
                home,
                &failure.id,
                "halcyon",
                &failure.info,
                &|| true,
                None,
                &|phase| {
                    if phase == interrupted {
                        assert!(failure
                            .run("halcyon")
                            .is_err_and(|error| error.contains("正在执行")));
                        return Err("合成故障".into());
                    }
                    Ok(())
                },
            );
            assert_eq!(result.unwrap_err(), "合成故障");
            assert_eq!(fs::read(&failure.path).unwrap(), failure.original);
            assert_eq!(
                read_row(&failure.db(), &failure.id).unwrap().provider,
                "halcyon"
            );
            assert!(!failure.marker().exists());
        }
        failure
            .db()
            .execute_batch(
                "CREATE TRIGGER reject_change BEFORE UPDATE ON threads
            BEGIN SELECT RAISE(ABORT, 'synthetic'); END;",
            )
            .unwrap();
        assert_eq!(failure.run("halcyon").unwrap_err(), DB_ERROR);
        assert_eq!(fs::read(&failure.path).unwrap(), failure.original);
        assert!(!failure.marker().exists());
        failure
            .db()
            .execute("DROP TRIGGER reject_change", [])
            .unwrap();
        failure.run("halcyon").unwrap();

        let blocked = fixture("halcyon", "openai");
        let state = Cell::new(true);
        let result = execute(
            blocked.home.path(),
            &blocked.id,
            "halcyon",
            &blocked.info,
            &|| state.get(),
            None,
            &|step| {
                if step == Step::AfterAppend {
                    state.set(false);
                }
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err(), PENDING);
        assert!(blocked.marker().is_file());
        assert!(has_pending_migration(blocked.home.path()));
        let pending = fs::read(&blocked.path).unwrap();
        assert!(pending.starts_with(&blocked.original));
        assert_eq!(blocked.run("halcyon").unwrap_err(), PENDING);
        assert_eq!(fs::read(&blocked.path).unwrap(), pending);
        assert_eq!(
            read_row(&blocked.db(), &blocked.id).unwrap().provider,
            "halcyon"
        );

        let unknown = fixture("halcyon", "openai");
        unknown
            .db()
            .execute("UPDATE threads SET model_provider = 'unknown'", [])
            .unwrap();
        assert_eq!(unknown.run("halcyon").unwrap_err(), SETTINGS);
        assert!(!unknown.marker().exists());
        assert_eq!(fs::read(&unknown.path).unwrap(), unknown.original);

        let archived = fixture("halcyon", "openai");
        archived
            .db()
            .execute("UPDATE threads SET archived = 1", [])
            .unwrap();
        assert!(archived.run("halcyon").is_err_and(|e| e.contains("归档")));
        assert_eq!(fs::read(&archived.path).unwrap(), archived.original);
        let future = fixture("halcyon", "openai");
        Connection::open(future.home.path().join("state_6.sqlite")).unwrap();
        assert_eq!(future.run("halcyon").unwrap_err(), DB_ERROR);
        assert_eq!(fs::read(&future.path).unwrap(), future.original);

        let effort_changed = fixture("halcyon", "openai");
        let result = execute(
            effort_changed.home.path(),
            &effort_changed.id,
            "halcyon",
            &effort_changed.info,
            &|| true,
            None,
            &|step| {
                if step == Step::BeforeCommit {
                    fs::write(
                        effort_changed.home.path().join("config.toml"),
                        "model_reasoning_effort = 'medium'\n",
                    )
                    .unwrap();
                }
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err(), CHANGED);
        assert_eq!(
            fs::read(&effort_changed.path).unwrap(),
            effort_changed.original
        );
        assert_eq!(
            read_row(&effort_changed.db(), &effort_changed.id)
                .unwrap()
                .provider,
            "halcyon"
        );
        assert!(!has_pending_migration(effort_changed.home.path()));

        let concurrent = fixture("halcyon", "openai");
        let result = execute(
            concurrent.home.path(),
            &concurrent.id,
            "halcyon",
            &concurrent.info,
            &|| true,
            None,
            &|step| {
                if step == Step::AfterAppend {
                    let other = OpenOptions::new().append(true).open(&concurrent.path);
                    #[cfg(windows)]
                    {
                        assert_eq!(other.unwrap_err().raw_os_error(), Some(32)); // ERROR_SHARING_VIOLATION
                        assert!(File::open(&concurrent.path).is_ok());
                    }
                    #[cfg(not(windows))]
                    other
                        .unwrap()
                        .write_all(b"foreign concurrent bytes")
                        .unwrap();
                }
                Ok(())
            },
        );
        #[cfg(windows)]
        assert!(result.is_ok());
        #[cfg(not(windows))]
        {
            assert_eq!(result.unwrap_err(), PENDING);
            assert!(fs::read(&concurrent.path)
                .unwrap()
                .ends_with(b"foreign concurrent bytes"));
            assert_eq!(
                read_row(&concurrent.db(), &concurrent.id).unwrap().provider,
                "halcyon"
            );
        }
    }

    #[test]
    fn rollback_only_truncates_verified_prefix_of_its_own_append() {
        let _serial = TEST_MIGRATION_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample");
        let original = b"original JSONL bytes\n";
        let tail = b"planned appended record\n";
        let hash = Sha256::digest(original).into();
        for suffix in [&tail[..7], b"unexpected foreign append".as_slice()] {
            let data = [original.as_slice(), suffix].concat();
            fs::write(&path, &data).unwrap();
            let mut file = open_rollout_writer(&path, false).unwrap();
            let result = restore_prefix(&mut file, original.len() as u64, hash, tail, &|| true);
            drop(file);
            if suffix == &tail[..7] {
                assert!(result.is_ok());
                assert_eq!(fs::read(&path).unwrap(), original);
            } else {
                assert_eq!(result.unwrap_err(), PENDING);
                assert_eq!(fs::read(&path).unwrap(), data);
            }
        }
    }

    fn exercise_compressed_active_shard() {
        for db_points_to_zst in [false, true] {
            let sample = fixture("openai", "halcyon");
            let home = sample.home.path();
            let compressed = zstd::stream::encode_all(sample.original.as_slice(), 3).unwrap();
            let zst_path = sample.path.with_file_name(format!(
                "{}.zst",
                sample.path.file_name().unwrap().to_str().unwrap()
            ));
            fs::remove_file(&sample.path).unwrap();
            fs::write(&zst_path, &compressed).unwrap();
            if db_points_to_zst {
                sample
                    .db()
                    .execute(
                        "UPDATE threads SET rollout_path = ?1 WHERE id = ?2",
                        params![zst_path.to_str().unwrap(), sample.id],
                    )
                    .unwrap();
            }

            // 预检通过（兼容同名 .jsonl.zst 与直指 .jsonl.zst）
            let preview = crate::migration::preview(home, &sample.id, &sample.info).unwrap();
            assert!(preview.replay_error.is_none(), "{:?}", preview.replay_error);
            assert!(
                preview.migration_error.is_none(),
                "{:?}",
                preview.migration_error
            );

            // 故障注入后精确回滚压缩分片，且不留 pending 标记
            for interrupted in [Step::AfterAppend, Step::BeforeCommit] {
                let err = execute(
                    home,
                    &sample.id,
                    "openai",
                    &sample.info,
                    &|| true,
                    None,
                    &|phase| {
                        if phase == interrupted {
                            Err("压缩分片合成故障".into())
                        } else {
                            Ok(())
                        }
                    },
                )
                .unwrap_err();
                assert_eq!(err, "压缩分片合成故障");
                assert_eq!(fs::read(&zst_path).unwrap(), compressed);
                assert_eq!(
                    read_row(&sample.db(), &sample.id).unwrap().provider,
                    "openai"
                );
                assert!(!sample.marker().exists());
            }

            // 正式执行迁移（追加独立 zstd frame）
            sample.run("openai").unwrap();
            let after_raw = fs::read(&zst_path).unwrap();
            assert!(after_raw.starts_with(&compressed));
            assert!(after_raw.len() > compressed.len());

            // 解压后原始前缀字节完整无损且偏移不变
            let mut decoded = Vec::new();
            zstd::stream::read::Decoder::new(after_raw.as_slice())
                .unwrap()
                .read_to_end(&mut decoded)
                .unwrap();
            assert!(decoded.starts_with(&sample.original));
            let tail: Vec<Value> = decoded[sample.original.len()..]
                .split(|b| *b == b'\n')
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::from_slice(line).unwrap())
                .collect();
            assert_eq!(tail.len(), 2);
            assert_eq!(tail[0]["ordinal"], 7);
            assert_eq!(tail[1]["ordinal"], 8);
            assert_eq!(
                tail[1]["payload"]["thread_settings"]["model_provider_id"],
                "halcyon"
            );

            let row = read_row(&sample.db(), &sample.id).unwrap();
            assert_eq!(row.provider, "halcyon");
            assert_eq!(row.model, "target-model");
            assert_eq!(row.effort.as_deref(), Some("high"));

            // 相邻压缩备份与原文件逐字节一致
            let zst_backup = fs::read_dir(zst_path.parent().unwrap())
                .unwrap()
                .flatten()
                .find(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .contains(".jsonl.zst.bak-migration-")
                })
                .unwrap();
            assert_eq!(fs::read(zst_backup.path()).unwrap(), compressed);

            // 幂等再执行不改变磁盘文件
            sample.run("openai").unwrap();
            assert_eq!(fs::read(&zst_path).unwrap(), after_raw);

            // 回放预检可无损读取多 frame zstd
            let report =
                crate::migration_history::inspect(&home.join("sessions"), &sample.id, &zst_path)
                    .unwrap();
            assert_eq!(report.complete_tool_pairs, 1);
            assert_eq!(report.encrypted_reasoning, 0);
            assert_eq!(report.incomplete_tools, 0);
        }

        // 若压缩活动分片仍被子分片引用，必须 fail closed 且不修改磁盘
        let non_leaf = fixture("openai", "halcyon");
        let home = non_leaf.home.path();
        let compressed = zstd::stream::encode_all(non_leaf.original.as_slice(), 3).unwrap();
        let zst_path = non_leaf.path.with_file_name(format!(
            "{}.zst",
            non_leaf.path.file_name().unwrap().to_str().unwrap()
        ));
        fs::remove_file(&non_leaf.path).unwrap();
        fs::write(&zst_path, &compressed).unwrap();
        let child_path = home
            .join("sessions")
            .join(format!("rollout-{}_child.jsonl", non_leaf.id));
        let child_meta = json!({
            "type": "session_meta",
            "ordinal": 0,
            "payload": {
                "id": non_leaf.id,
                "history_base": {
                    "thread_id": non_leaf.id,
                    "end_byte_offset": non_leaf.original.len(),
                    "end_ordinal_exclusive": 7
                }
            }
        });
        fs::write(&child_path, format!("{child_meta}\n")).unwrap();
        let err = non_leaf.run("openai").unwrap_err();
        assert!(err.contains("子分片引用"), "unexpected error: {err}");
        assert_eq!(fs::read(&zst_path).unwrap(), compressed);
        assert!(!non_leaf.marker().exists());

        // 允许任意非空且不同的源/目标提供商迁移（如 custom -> halcyon、other-vendor -> halcyon）
        let legacy_src = fixture("custom", "halcyon");
        legacy_src.run("custom").unwrap();
        assert_eq!(
            read_row(&legacy_src.db(), &legacy_src.id).unwrap().provider,
            "halcyon"
        );
        let other_vendor = fixture("other-vendor", "halcyon");
        other_vendor.run("other-vendor").unwrap();
        assert_eq!(
            read_row(&other_vendor.db(), &other_vendor.id)
                .unwrap()
                .provider,
            "halcyon"
        );

        // 拒绝同提供商迁移及空提供商
        let same_provider = fixture("halcyon", "halcyon");
        let err = same_provider.run("halcyon").unwrap_err();
        assert!(err.contains("非空且不同"), "unexpected error: {err}");
        let empty_src = fixture("custom", "halcyon");
        let err = empty_src.run("  ").unwrap_err();
        assert!(err.contains("非空且不同"), "unexpected error: {err}");
    }

    fn exercise_fast_repair_and_batch_snapshot() {
        // 1) 同提供商快路径：明文 .jsonl + 幂等 + 故障回滚
        let plain = fixture("halcyon", "halcyon");
        let home = plain.home.path();
        let snap = create_state_db_snapshot(home, &|| true).unwrap();
        assert!(snap.backup_path().is_file());
        // 故障注入后精确回滚
        let err = fast_repair_model_inner(
            home,
            &plain.id,
            Some(&plain.info),
            None,
            &|| true,
            Some(&snap),
            &|step| {
                if step == Step::AfterAppend {
                    Err("快路径合成故障".into())
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert_eq!(err, "快路径合成故障");
        assert_eq!(fs::read(&plain.path).unwrap(), plain.original);
        assert_eq!(
            read_row(&plain.db(), &plain.id).unwrap().model,
            "source-model"
        );
        assert!(!plain.marker().exists());

        // 正式快路径执行
        let res = fast_repair_model(home, &plain.id, &plain.info, &|| true, Some(&snap)).unwrap();
        assert!(matches!(res, FastRepairOutcome::Done(ref m) if m[0].contains("fast")));
        let after_plain = fs::read(&plain.path).unwrap();
        assert!(after_plain.starts_with(&plain.original));
        assert_eq!(
            read_row(&plain.db(), &plain.id).unwrap().model,
            "target-model"
        );
        // 幂等再执行
        let res2 = fast_repair_model(home, &plain.id, &plain.info, &|| true, Some(&snap)).unwrap();
        assert!(matches!(res2, FastRepairOutcome::Done(_)));
        assert_eq!(fs::read(&plain.path).unwrap(), after_plain);

        // 2) 同提供商快路径：压缩 .jsonl.zst 叶子分片（共享快照只保留 1 份 sqlite 备份）
        let zst_fx = fixture("halcyon", "halcyon");
        let zhome = zst_fx.home.path();
        let compressed = zstd::stream::encode_all(zst_fx.original.as_slice(), 3).unwrap();
        let zst_path = zst_fx.path.with_file_name(format!(
            "{}.zst",
            zst_fx.path.file_name().unwrap().to_str().unwrap()
        ));
        fs::remove_file(&zst_fx.path).unwrap();
        fs::write(&zst_path, &compressed).unwrap();
        let zsnap = create_state_db_snapshot(zhome, &|| true).unwrap();
        let zres =
            fast_repair_model(zhome, &zst_fx.id, &zst_fx.info, &|| true, Some(&zsnap)).unwrap();
        assert!(matches!(zres, FastRepairOutcome::Done(_)));
        let zafter = fs::read(&zst_path).unwrap();
        assert!(zafter.starts_with(&compressed));
        let mut decoded = Vec::new();
        zstd::stream::read::Decoder::new(zafter.as_slice())
            .unwrap()
            .read_to_end(&mut decoded)
            .unwrap();
        assert!(decoded.starts_with(&zst_fx.original));
        assert_eq!(
            read_row(&zst_fx.db(), &zst_fx.id).unwrap().model,
            "target-model"
        );

        // 仅生成 1 份 state_5.sqlite 快照备份
        let db_backups: Vec<_> = fs::read_dir(zhome)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .contains(".sqlite.bak-migration-")
            })
            .collect();
        assert_eq!(db_backups.len(), 1);

        // 3) 未知新 schema（state_6.sqlite）平滑回退 app-server
        let future = fixture("halcyon", "halcyon");
        Connection::open(future.home.path().join("state_6.sqlite")).unwrap();
        let fres = fast_repair_model(future.home.path(), &future.id, &future.info, &|| true, None)
            .unwrap();
        assert!(matches!(fres, FastRepairOutcome::Fallback(_)));

        // 4) 缺失 thread_settings_applied 模板平滑回退 app-server
        let no_tpl = fixture("halcyon", "halcyon");
        let meta_only = format!(
            "{}\n",
            json!({"timestamp":"2025-01-01T00:00:00Z","ordinal":0,"type":"session_meta","payload":{"id":no_tpl.id,"model_provider":"halcyon"}})
        );
        fs::write(&no_tpl.path, meta_only).unwrap();
        let tres = fast_repair_model(no_tpl.home.path(), &no_tpl.id, &no_tpl.info, &|| true, None)
            .unwrap();
        assert!(matches!(tres, FastRepairOutcome::Fallback(_)));

        // 5) 非叶子压缩分片平滑回退 app-server
        let nl = fixture("halcyon", "halcyon");
        let nl_comp = zstd::stream::encode_all(nl.original.as_slice(), 3).unwrap();
        let nl_zst = nl.path.with_file_name(format!(
            "{}.zst",
            nl.path.file_name().unwrap().to_str().unwrap()
        ));
        fs::remove_file(&nl.path).unwrap();
        fs::write(&nl_zst, &nl_comp).unwrap();
        let child = nl
            .home
            .path()
            .join("sessions")
            .join(format!("rollout-{}_child.jsonl", nl.id));
        fs::write(
            child,
            format!(
                "{}\n",
                json!({"type":"session_meta","ordinal":0,"payload":{"id":nl.id,"history_base":{"thread_id":nl.id,"end_byte_offset":nl.original.len(),"end_ordinal_exclusive":7}}})
            ),
        )
        .unwrap();
        let nl_res = fast_repair_model(nl.home.path(), &nl.id, &nl.info, &|| true, None).unwrap();
        assert!(matches!(nl_res, FastRepairOutcome::Fallback(_)));
        assert_eq!(fs::read(&nl_zst).unwrap(), nl_comp);

        // 5b) DB thread_source 为空但 rollout 首行含 guardian_review 标记 -> 直接 Skipped
        let gd = fixture("halcyon", "halcyon");
        gd.db()
            .execute(
                "UPDATE threads SET thread_source = NULL WHERE id = ?1",
                [&gd.id],
            )
            .unwrap();
        let gd_text = String::from_utf8(gd.original.to_vec()).unwrap().replace(
            &format!("\"id\":\"{}\"", gd.id),
            &format!(
                "\"id\":\"{}\",\"source\":{{\"subagent\":{{\"other\":\"guardian\"}}}}",
                gd.id
            ),
        );
        fs::write(&gd.path, gd_text.as_bytes()).unwrap();
        let gd_res = fast_repair_model(gd.home.path(), &gd.id, &gd.info, &|| true, None).unwrap();
        assert!(
            matches!(gd_res, FastRepairOutcome::Skipped(_)),
            "expected Skipped for guardian rollout payload, got {gd_res:?}"
        );

        // 6) 批量迁移共享快照：同一个批次 2 条任务共用 1 份 state_5.sqlite 备份，每任务各留 1 份分片备份
        let batch = fixture("openai", "halcyon");
        let bhome = batch.home.path();
        let id2 = uuid::Uuid::new_v4().to_string();
        let path2 = bhome.join("sessions").join(format!("rollout-{id2}.jsonl"));
        let raw2 = batch.original.to_vec();
        let text2 = String::from_utf8(raw2).unwrap().replace(&batch.id, &id2);
        fs::write(&path2, text2.as_bytes()).unwrap();
        batch
            .db()
            .execute(
                "INSERT INTO threads VALUES (?1, ?2, 'openai', 'source-model', ?3, 'low', 'project', 'user', 0)",
                params![id2, path2.to_str(), bhome.join("project").to_str()],
            )
            .unwrap();
        let bsnap = create_state_db_snapshot(bhome, &|| true).unwrap();
        migrate_with_snapshot(
            bhome,
            &batch.id,
            "openai",
            &batch.info,
            &|| true,
            Some(&bsnap),
        )
        .unwrap();
        migrate_with_snapshot(bhome, &id2, "openai", &batch.info, &|| true, Some(&bsnap)).unwrap();
        let batch_db_backups: Vec<_> = fs::read_dir(bhome)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .contains(".sqlite.bak-migration-")
            })
            .collect();
        assert_eq!(batch_db_backups.len(), 1);
        let shard_backups: Vec<_> = fs::read_dir(bhome.join("sessions"))
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .contains(".jsonl.bak-migration-")
            })
            .collect();
        assert_eq!(shard_backups.len(), 2);
    }

    fn exercise_enqueue_provider_change() {
        use crate::auto_repair::AutoRepair;

        // 任务当前在 custom，但 config.toml 全局活跃是 halcyon；
        // 用户显式要求将任务切换到 openai / gpt-5（不同于全局默认）。
        let sample = fixture("custom", "openai");
        let home = sample.home.path();
        fs::write(
            home.join("config.toml"),
            "model_provider = 'halcyon'\nmodel = 'hcy-demo/m1'\nmodel_reasoning_effort = 'high'\n\n[model_providers.halcyon]\nname = 'Codex Switch'\n",
        )
        .unwrap();

        // 同目标提供商任务 -> 应跳过
        let same_id = uuid::Uuid::new_v4().to_string();
        let same_path = home
            .join("sessions")
            .join(format!("rollout-{same_id}.jsonl"));
        let same_text = String::from_utf8(sample.original.clone())
            .unwrap()
            .replace(&sample.id, &same_id)
            .replace("source-model", "gpt-5")
            .replace("custom", "openai");
        fs::write(&same_path, same_text.as_bytes()).unwrap();
        sample
            .db()
            .execute(
                "INSERT INTO threads VALUES (?1, ?2, 'openai', 'gpt-5', ?3, 'low', 'project', 'user', 0)",
                params![same_id, same_path.to_str(), home.join("project").to_str()],
            )
            .unwrap();

        // 已归档任务 -> 应跳过
        let arch_id = uuid::Uuid::new_v4().to_string();
        let arch_path = home
            .join("sessions")
            .join(format!("rollout-{arch_id}.jsonl"));
        let arch_text = String::from_utf8(sample.original.clone())
            .unwrap()
            .replace(&sample.id, &arch_id);
        fs::write(&arch_path, arch_text.as_bytes()).unwrap();
        sample
            .db()
            .execute(
                "INSERT INTO threads VALUES (?1, ?2, 'custom', 'source-model', ?3, 'low', 'project', 'user', 1)",
                params![arch_id, arch_path.to_str(), home.join("project").to_str()],
            )
            .unwrap();

        let mut ar = AutoRepair::load(home);
        let report = ar
            .enqueue_provider_change(
                home,
                &[sample.id.clone(), same_id.clone(), arch_id.clone()],
                "openai",
                "gpt-5",
            )
            .unwrap();
        assert_eq!(report.enqueued, 1, "{report:?}");
        assert_eq!(report.skipped.len(), 2, "{report:?}");
        assert!(report
            .skipped
            .iter()
            .any(|s| s.thread_id == same_id && s.reason.contains("已是目标提供商")));
        assert!(report
            .skipped
            .iter()
            .any(|s| s.thread_id == arch_id && s.reason.contains("已归档")));

        let counts = ar.execute_with_probe(None, home, home, &mut |_, _, _, _, _| {}, |_| false);
        assert_eq!(counts.done, 1, "{:?}", AutoRepair::load_history(home));
        let row = read_row(&sample.db(), &sample.id).unwrap();
        assert_eq!(row.provider, "openai");
        assert_eq!(row.model, "gpt-5");
    }

    fn exercise_plan_b_checkpoint_migration() {
        let sample = fixture("custom", "openai");
        let cwd = sample.home.path().join("project");
        let retained = json!({
            "assistant_messages": ["a1"],
            "assistant_messages_incomplete": false,
            "incomplete": false,
            "next_order": 3,
            "sender_deliveries": [],
            "user_messages": ["u1"],
            "user_messages_incomplete": false,
            "verified_answers": []
        });
        let settings = json!({
            "model": "source-model",
            "model_provider_id": "custom",
            "cwd": cwd,
            "reasoning_effort": "low",
            "approval_policy": "never",
            "approvals_reviewer": "user",
            "permission_profile": {"type": "disabled"},
            "collaboration_mode": {"mode": "default", "settings": {"model": "source-model", "reasoning_effort": "low"}}
        });
        let records = [
            json!({"type": "session_meta", "ordinal": 0, "payload": {"id": sample.id, "model_provider": "custom"}}),
            json!({
                "type": "compacted",
                "ordinal": 1,
                "payload": {
                    "message": "",
                    "replacement_history": [
                        {"type": "message", "role": "user", "content": []},
                        {"type": "reasoning", "encrypted_content": "main-enc"}
                    ],
                    "retained_context": retained,
                    "guardian_history": [
                        {"type": "message", "role": "user", "content": []},
                        {"type": "reasoning", "encrypted_content": "g-enc"},
                        {"type": "function_call", "call_id": "g-orphan", "name": "f", "arguments": "{}"}
                    ],
                    "resume_metadata": {
                        "multi_agent_version": 2,
                        "last_started_turn_id": "old-turn",
                        "turn_attribution": {"origin": "old"},
                        "dynamic_tools": [{"name": "old"}],
                        "previous_turn_settings": {"model": "source-model", "approval_policy": "never"}
                    }
                }
            }),
            json!({"type": "event_msg", "ordinal": 2, "payload": {"type": "task_started", "turn_id": "new-turn"}}),
            json!({"type": "dynamic_tools_updated", "ordinal": 3, "payload": {"thread_id": sample.id, "tools": [{"name": "new"}]}}),
            json!({
                "type": "event_msg",
                "ordinal": 4,
                "timestamp": "2026-01-01T00:00:00Z",
                "payload": {
                    "type": "thread_settings_applied",
                    "thread_id": sample.id,
                    "thread_settings": settings
                }
            }),
        ];
        let mut body = String::new();
        for r in &records {
            body.push_str(&serde_json::to_string(r).unwrap());
            body.push('\n');
        }
        fs::write(&sample.path, &body).unwrap();
        let before_len = body.len();

        sample.run("custom").unwrap();

        let after = fs::read_to_string(&sample.path).unwrap();
        assert!(after.starts_with(&body));
        let tail: Vec<Value> = after[before_len..]
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0]["type"], "compacted");
        let cp = &tail[0]["payload"];
        assert_eq!(cp["retained_context"], retained);
        assert_eq!(cp["guardian_history"].as_array().unwrap().len(), 1);
        assert_eq!(cp["guardian_history"][0]["type"], "message");
        assert_eq!(cp["resume_metadata"]["last_started_turn_id"], "new-turn");
        assert_eq!(
            cp["resume_metadata"]["dynamic_tools"],
            json!([{"name": "new"}])
        );
        assert_eq!(
            cp["resume_metadata"]["previous_turn_settings"]["model"],
            "target-model"
        );
        let row = read_row(&sample.db(), &sample.id).unwrap();
        assert_eq!(row.provider, "openai");
        assert_eq!(row.model, "target-model");
    }
    #[test]
    fn fast_cwd_repair_preserves_provider_model_effort_prefix_and_rolls_back() {
        let _serial = TEST_MIGRATION_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let sample = fixture("custom", "custom");
        let home = sample.home.path();
        let target_dir = home.join("new-existing-cwd");
        fs::create_dir(&target_dir).unwrap();
        let missing_cwd = home.join("missing-old-cwd");
        sample
            .db()
            .execute(
                "UPDATE threads SET cwd = ?1",
                params![missing_cwd.to_str().unwrap()],
            )
            .unwrap();
        let raw_text = String::from_utf8(sample.original.clone()).unwrap();
        let orig_cwd_json = serde_json::to_string(home.join("project").to_str().unwrap()).unwrap();
        let miss_cwd_json = serde_json::to_string(missing_cwd.to_str().unwrap()).unwrap();
        let new_content = raw_text.replace(&orig_cwd_json, &miss_cwd_json);
        fs::write(&sample.path, &new_content).unwrap();
        let original_bytes = new_content.as_bytes().to_vec();

        // 1) 快路径成功：只改 cwd，保留 provider/model/effort 与历史前缀逐字节不变。
        let res = fast_repair_cwd(home, &sample.id, &target_dir, &|| true, None).unwrap();
        assert!(matches!(res, FastRepairOutcome::Done(_)), "{res:?}");
        let after = fs::read(&sample.path).unwrap();
        assert!(after.starts_with(&original_bytes), "历史前缀必须逐字节不变");
        assert!(!has_pending_migration(home));
        let row = read_row(&sample.db(), &sample.id).unwrap();
        assert_eq!(row.cwd, target_dir.to_str().unwrap());
        assert_eq!(row.provider, "custom");
        assert_eq!(row.model, "source-model");
        assert_eq!(row.effort.as_deref(), Some("low"));
        assert_eq!(row.project.as_deref(), Some("project"));
        let last_line = after
            .split(|b| *b == b'\n')
            .rfind(|l| !l.is_empty())
            .unwrap();
        let rec: Value = serde_json::from_slice(last_line).unwrap();
        assert_eq!(rec["type"], "event_msg");
        assert_eq!(rec["payload"]["type"], "thread_settings_applied");
        assert_eq!(
            rec["payload"]["thread_settings"]["cwd"],
            target_dir.to_str().unwrap()
        );
        assert_eq!(rec["payload"]["thread_settings"]["model"], "source-model");
        assert_eq!(
            rec["payload"]["thread_settings"]["model_provider_id"],
            "custom"
        );
        assert_eq!(rec["payload"]["thread_settings"]["reasoning_effort"], "low");

        // 2) 幂等：再次调用为 Skipped，文件不再增长。
        let size_after = after.len();
        let res2 = fast_repair_cwd(home, &sample.id, &target_dir, &|| true, None).unwrap();
        assert!(matches!(res2, FastRepairOutcome::Skipped(_)));
        assert_eq!(fs::read(&sample.path).unwrap().len(), size_after);

        // 3) 注入 AfterAppend 失败：回滚追加内容，DB 行不变，无 pending 标记残留。
        sample
            .db()
            .execute(
                "UPDATE threads SET cwd = ?1",
                params![missing_cwd.to_str().unwrap()],
            )
            .unwrap();
        let before_rb = fs::read(&sample.path).unwrap();
        let rb_res = fast_repair_model_inner(
            home,
            &sample.id,
            None,
            Some(&target_dir),
            &|| true,
            None,
            &|step| {
                if step == Step::AfterAppend {
                    Err("合成失败".into())
                } else {
                    Ok(())
                }
            },
        );
        assert!(rb_res.is_err());
        assert_eq!(fs::read(&sample.path).unwrap(), before_rb);
        let rb_row = read_row(&sample.db(), &sample.id).unwrap();
        assert_eq!(rb_row.cwd, missing_cwd.to_str().unwrap());
        assert_eq!(rb_row.provider, "custom");
        assert_eq!(rb_row.model, "source-model");
        assert_eq!(rb_row.effort.as_deref(), Some("low"));
        assert!(!has_pending_migration(home));

        // 4) 不存在目标目录拒绝且不改文件。
        let bad_target = home.join("does-not-exist-target");
        let res4 = fast_repair_cwd(home, &sample.id, &bad_target, &|| true, None).unwrap();
        assert!(matches!(res4, FastRepairOutcome::Fallback(_)));
        assert_eq!(fs::read(&sample.path).unwrap(), before_rb);
    }

    #[test]
    fn subagent_missing_cwd_maps_parent_project_root_via_global_state_sqlite() {
        let _serial = TEST_MIGRATION_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let sample = fixture("custom", "custom");
        let home = sample.home.path();
        let parent_root = home.join("parent-project-root");
        fs::create_dir_all(&parent_root).unwrap();
        let gs = Connection::open(home.join(".codex-global-state.sqlite")).unwrap();
        gs.execute_batch(
            "CREATE TABLE settings (scope TEXT, key TEXT, value TEXT, PRIMARY KEY(scope, key));",
        )
        .unwrap();
        gs.execute(
            "INSERT INTO settings VALUES ('global', 'local-projects', ?1)",
            [serde_json::to_string(
                &json!([{"id":"parent-proj","name":"ParentProj","rootPaths":[parent_root]}]),
            )
            .unwrap()],
        )
        .unwrap();
        let parent_id = uuid::Uuid::new_v4().to_string();
        gs.execute(
            "INSERT INTO settings VALUES ('global', 'thread-project-assignments', ?1)",
            [
                serde_json::to_string(&json!({ parent_id.clone(): {"projectId":"parent-proj"} }))
                    .unwrap(),
            ],
        )
        .unwrap();
        drop(gs);
        sample
            .db()
            .execute("ALTER TABLE threads ADD COLUMN source TEXT", [])
            .unwrap();
        sample
            .db()
            .execute(
                "UPDATE threads SET project_id = NULL, source = ?1",
                params![
                    json!({"subagent":{"thread_spawn":{"parent_thread_id":parent_id}}}).to_string()
                ],
            )
            .unwrap();
        let missing = home.join("gone-child-cwd");
        sample
            .db()
            .execute("UPDATE threads SET cwd = ?1", [missing.to_str().unwrap()])
            .unwrap();
        let clean_root = clean_local_path_string(&parent_root);
        assert_eq!(
            mapped_cwd(
                home,
                &sample.id,
                &read_row(&sample.db(), &sample.id).unwrap()
            )
            .unwrap(),
            clean_root
        );
    }

    #[test]
    fn subagent_unapproved_item_stays_pending_and_executes_after_approval() {
        let _serial = TEST_MIGRATION_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use crate::auto_repair::{AutoRepair, QueueStatus};
        let sample = fixture("custom", "openai");
        let home = sample.home.path();
        let data_dir = home.join("app-data");
        fs::create_dir_all(&data_dir).unwrap();
        let tid = sample.id.clone();
        // 同提供商模型切换（openai -> openai，不同模型）走官方 resume/快路径模型修复。
        sample
            .db()
            .execute(
                "UPDATE threads SET model_provider = 'openai' WHERE id = ?1",
                params![tid],
            )
            .unwrap();
        sample
            .db()
            .execute(
                "UPDATE threads SET thread_source = 'subagent' WHERE id = ?1",
                params![tid],
            )
            .unwrap();
        sample
            .db()
            .execute(
                "UPDATE threads SET model = 'source-model' WHERE id = ?1",
                params![tid],
            )
            .unwrap();
        // 用完整一致的 settings 构造分片，保证 scan_fast_repair_plan 校验通过。
        let settings = json!({
            "model":"source-model", "model_provider_id":"openai",
            "cwd": home.join("project"),
            "reasoning_effort":"low", "approval_policy":"never", "approvals_reviewer":"user",
            "permission_profile":{"type":"disabled"},
            "collaboration_mode":{"mode":"default","settings":{"model":"source-model"}}
        });
        let rec1 = json!({"type":"session_meta","ordinal":0,"timestamp":"2026-01-01T00:00:00Z","payload":{"id":tid,"model_provider":"openai","cwd":home.join("project")}});
        let rec2 = json!({"type":"event_msg","ordinal":1,"timestamp":"2026-01-01T00:00:01Z","payload":{"type":"thread_settings_applied","thread_id":tid,"thread_settings":settings}});
        let before_bytes = format!("{rec1}\n{rec2}\n");
        fs::write(&sample.path, &before_bytes).unwrap();

        let mut ar = AutoRepair::load(&data_dir);
        let r = ar
            .enqueue_provider_change(home, std::slice::from_ref(&tid), "openai", "target-model")
            .unwrap();
        assert_eq!(r.enqueued, 1, "{:?}", r.skipped);
        assert!(ar.queue.items[0].requires_validation);
        ar.save();
        let mut ar = AutoRepair::load(&data_dir);
        assert_eq!(ar.queue.ready_count(u64::MAX / 2), 0);

        let counts = ar.execute_with_probe(
            None,
            data_dir.as_path(),
            home,
            &mut |_, _, _, _, _| {},
            |_| false,
        );
        assert_eq!(counts.done, 0);
        assert_eq!(ar.queue.items[0].status, QueueStatus::Pending);
        assert!(ar.queue.items[0].requires_validation);
        assert_eq!(fs::read(&sample.path).unwrap(), before_bytes.as_bytes());
        assert!(AutoRepair::load_history(&data_dir).is_empty());

        assert_eq!(ar.approve_subagent_migration(std::slice::from_ref(&tid)), 1);
        let after_approve = AutoRepair::load(&data_dir);
        assert!(!after_approve.queue.items[0].requires_validation);
        let mut ar = after_approve;
        let counts = ar.execute_with_probe(
            None,
            data_dir.as_path(),
            home,
            &mut |_, _, _, _, _| {},
            |_| false,
        );
        assert_eq!(counts.done, 1, "放行后应执行完成");
        assert_eq!(ar.queue.pending_count(), 0);
        assert_eq!(
            read_row(&sample.db(), &sample.id).unwrap().model,
            "target-model"
        );
        let after = fs::read(&sample.path).unwrap();
        assert!(
            after.starts_with(before_bytes.as_bytes()),
            "原始历史前缀逐字节不变"
        );
        assert!(!has_pending_migration(home));
    }
}
