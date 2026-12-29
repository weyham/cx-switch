//! multi-agent v2 子代理迁移的隔离副本验收。
//!
//! 只在系统临时目录中的独立 `CODEX_HOME` 副本上执行官方预检、本地迁移、
//! 官方 `thread/resume` 与一次最小测试 `turn`，真实源任务只读 / 一致性备份快照。
//! 通过 SHA-256 复核验收前后原任务文件一致，并在任何结果下清理临时目录。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::appserver::AppServerClient;
use crate::rewrite::ModelInfo;

const VALIDATION_PROMPT: &str = "Please reply with OK only.";
const RESUME_TIMEOUT: Duration = Duration::from_secs(45);
const TURN_TIMEOUT: Duration = Duration::from_secs(90);
const TOTAL_BUDGET: Duration = Duration::from_secs(240);
const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CHAIN_SHARDS: usize = 128;
/// 隔离验收禁用插件/远端市场/工具推荐，避免 app-server 后台拉起 `git ls-remote` 等子进程
/// 访问外部市场并因继承工作目录句柄而锁住待清理的临时目录。
const ISOLATED_DISABLE_ARGS: &[&str] = &[
    "--disable",
    "plugins",
    "--disable",
    "plugin_discovery_prefetch",
    "--disable",
    "remote_plugin",
    "--disable",
    "apps",
    "--disable",
    "tool_suggest",
];

static VALIDATION_MUTEX: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ValidationStepStatus {
    Passed,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialOrd, Ord, PartialEq, Eq)]
enum StepId {
    Snapshot,
    Preflight,
    Migrate,
    Resume,
    Turn,
    Original,
}

impl StepId {
    fn as_str(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Preflight => "preflight",
            Self::Migrate => "migrate",
            Self::Resume => "resume",
            Self::Turn => "turn",
            Self::Original => "original",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Snapshot => "建立隔离快照",
            Self::Preflight => "副本迁移预检",
            Self::Migrate => "副本本地迁移",
            Self::Resume => "官方恢复验证",
            Self::Turn => "官方测试 turn 验证",
            Self::Original => "原任务完整性校验",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ValidationStep {
    pub id: String,
    pub label: String,
    pub status: ValidationStepStatus,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubagentValidationReport {
    pub thread_id: String,
    pub target_provider: String,
    pub target_model: String,
    pub status: ValidationStepStatus,
    pub can_approve: bool,
    pub original_unchanged: bool,
    pub started_at: String,
    pub finished_at: String,
    pub steps: Vec<ValidationStep>,
}

fn rfc3339_now() -> String {
    jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

trait ValidationSession {
    fn run_turn(&mut self, thread_id: &str, prompt: &str) -> Result<(), String>;
}

struct RealSession {
    client: AppServerClient,
}

impl ValidationSession for RealSession {
    fn run_turn(&mut self, thread_id: &str, prompt: &str) -> Result<(), String> {
        self.client
            .run_turn_and_wait(thread_id, prompt, TURN_TIMEOUT)
            .map_err(|e| {
                if e.contains("unloaded multi-agent v2 sub-agent")
                    || e.contains("direct app-server input is not allowed")
                {
                    "官方拒绝向该 multi-agent v2 子代理直接发送测试 turn".to_string()
                } else {
                    e
                }
            })
    }
}

trait ValidationBackend {
    fn open_resume_session(
        &self,
        iso_home: &Path,
        thread_id: &str,
        model: &str,
        provider: &str,
    ) -> Result<Box<dyn ValidationSession>, String>;

    fn after_step(&self, _step: StepId, _iso_home: &Path) {}
}

struct RealBackend {
    codex_exe: Option<PathBuf>,
    extra_envs: Vec<(String, String)>,
}

impl ValidationBackend for RealBackend {
    fn open_resume_session(
        &self,
        iso_home: &Path,
        thread_id: &str,
        model: &str,
        provider: &str,
    ) -> Result<Box<dyn ValidationSession>, String> {
        let codex_exe = self
            .codex_exe
            .as_deref()
            .ok_or_else(|| "找不到本机捆绑 codex.exe，无法执行官方恢复验证".to_string())?;
        let mut envs = vec![
            (
                "CODEX_HOME".to_string(),
                iso_home.to_string_lossy().into_owned(),
            ),
            ("HOME".to_string(), iso_home.to_string_lossy().into_owned()),
        ];
        envs.extend(self.extra_envs.iter().cloned());
        let mut client =
            AppServerClient::spawn_with_args(codex_exe, iso_home, &envs, ISOLATED_DISABLE_ARGS)
                .map_err(|e| format!("无法启动隔离 app-server: {e}"))?;
        client
            .resume_with_overrides_timeout(
                thread_id,
                Some(model),
                Some(provider),
                None,
                RESUME_TIMEOUT,
            )
            .map_err(|e| {
                if e.contains("unloaded multi-agent v2 sub-agent")
                    || e.contains("direct app-server input is not allowed")
                {
                    "官方拒绝单独恢复该 multi-agent v2 子代理".to_string()
                } else {
                    e
                }
            })?;
        Ok(Box::new(RealSession { client }))
    }
}

struct TempHomeGuard {
    path: PathBuf,
}

impl Drop for TempHomeGuard {
    fn drop(&mut self) {
        // Windows 下新写入的 SQLite / rollout 句柄释放与杀软扫描可能滞后，
        // remove_dir_all 常先清空文件后暂时删不掉空目录，需带退避重试。
        for attempt in 0..14 {
            match fs::remove_dir_all(&self.path) {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) if attempt < 13 => std::thread::sleep(Duration::from_millis(150)),
                Err(_) => {
                    log::warn!("隔离验收临时目录清理未完成（已尝试重试）");
                    return;
                }
            }
        }
    }
}

fn sha256_file(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hex::encode(hasher.finalize()))
}

fn original_file_fingerprints(paths: &[PathBuf]) -> Vec<(PathBuf, Option<String>)> {
    let mut out: Vec<_> = paths.iter().map(|p| (p.clone(), sha256_file(p))).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn backup_sqlite_consistent(src: &Path, dst: &Path) -> Result<(), String> {
    let source = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| "无法只读打开源索引数据库".to_string())?;
    source
        .busy_timeout(Duration::from_secs(3))
        .map_err(|_| "源数据库忙超时设置失败".to_string())?;
    let mut dest = Connection::open_with_flags(
        dst,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .map_err(|_| "无法创建隔离索引数据库".to_string())?;
    dest.busy_timeout(Duration::from_secs(3))
        .map_err(|_| "隔离数据库超时设置失败".to_string())?;
    let started = Instant::now();
    {
        let backup =
            Backup::new(&source, &mut dest).map_err(|_| "数据库快照初始化失败".to_string())?;
        loop {
            if started.elapsed() > Duration::from_secs(30) {
                return Err("数据库快照超时".to_string());
            }
            match backup
                .step(4096)
                .map_err(|_| "数据库快照复制失败".to_string())?
            {
                StepResult::Done => break,
                StepResult::More => {}
                StepResult::Busy | StepResult::Locked => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                _ => return Err("数据库快照返回未知状态".to_string()),
            }
        }
    }
    let _: String = dest
        .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
        .map_err(|_| "隔离数据库日志模式整理失败".to_string())?;
    Ok(())
}

/// 生成隔离副本 `config.toml`：绑定目标 provider/model、移除会覆盖顶层模型的
/// `profile` 选择器，并跳过 `mcp_servers` / `hooks` 配置段，避免隔离验收拉起额外进程。
fn isolated_config_text(text: &str, target_provider: &str, target_model: &str) -> String {
    let quote = |v: &str| serde_json::to_string(v).unwrap_or_else(|_| "\"\"".to_string());
    let mut lines: Vec<String> = Vec::new();
    let mut in_top_level = true;
    let mut skip_section = false;
    let mut replaced_provider = false;
    let mut replaced_model = false;

    for line in text.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('#') && trimmed.starts_with('[') {
            let name = trimmed
                .trim_start_matches('[')
                .split(']')
                .next()
                .unwrap_or("")
                .trim();
            let excluded = name == "mcp_servers"
                || name.starts_with("mcp_servers.")
                || name == "hooks"
                || name.starts_with("hooks.");
            skip_section = excluded;
            in_top_level = false;
            if !skip_section {
                lines.push(line.to_string());
            }
            continue;
        }
        if skip_section {
            continue;
        }
        if in_top_level && !trimmed.starts_with('#') {
            let key = trimmed.split('=').next().unwrap_or("").trim();
            if key == "profile" {
                continue;
            }
            if key == "model_provider" {
                if !replaced_provider {
                    lines.push(format!("model_provider = {}", quote(target_provider)));
                    replaced_provider = true;
                }
                continue;
            }
            if key == "model" {
                if !replaced_model {
                    lines.push(format!("model = {}", quote(target_model)));
                    replaced_model = true;
                }
                continue;
            }
        }
        lines.push(line.to_string());
    }
    if !replaced_model {
        lines.insert(0, format!("model = {}", quote(target_model)));
    }
    if !replaced_provider {
        lines.insert(0, format!("model_provider = {}", quote(target_provider)));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn read_first_record(path: &Path) -> Result<serde_json::Value, String> {
    let file = File::open(path).map_err(|_| "无法读取分片首行".to_string())?;
    let stream: Box<dyn Read> = if path.extension().is_some_and(|e| e == "zst") {
        let mut decoder =
            zstd::stream::read::Decoder::new(file).map_err(|_| "无法解压分片首行".to_string())?;
        decoder
            .window_log_max(crate::codex_paths::ZSTD_WINDOW_LOG_MAX)
            .map_err(|_| "分片解压窗口超限".to_string())?;
        Box::new(decoder)
    } else {
        Box::new(file)
    };
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    let n = (&mut reader)
        .take(MAX_LINE_BYTES + 1)
        .read_until(b'\n', &mut line)
        .map_err(|_| "读取分片首行失败".to_string())?;
    if n == 0 || n as u64 > MAX_LINE_BYTES {
        return Err("分片首行大小异常".to_string());
    }
    serde_json::from_slice(&line).map_err(|_| "分片首行不是合法 JSON".to_string())
}

/// 收集原始会话根目录索引 `(ref_id -> 物理文件集合)` 并沿 `history_base` 找出完整链。
fn collect_chain_files(real_home: &Path, active_path: &Path) -> Result<Vec<PathBuf>, String> {
    let roots = crate::codex_paths::all_sessions_dirs(real_home);
    let canonical_roots: Vec<PathBuf> =
        roots.iter().filter_map(|r| r.canonicalize().ok()).collect();
    let mut by_ref: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut stack: Vec<PathBuf> = roots.iter().filter(|r| r.is_dir()).cloned().collect();
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(|_| "读取会话目录失败".to_string())? {
            let path = entry.map_err(|_| "读取会话目录项失败".to_string())?.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if !crate::repair::is_rollout_shard(&path) {
                continue;
            }
            let canon = path
                .canonicalize()
                .map_err(|_| "分片路径解析失败".to_string())?;
            if canon != path || !canonical_roots.iter().any(|root| canon.starts_with(root)) {
                return Err("分片路径越出会话根目录".to_string());
            }
            if let Some(ref_id) = crate::repair::shard_ref_id(&canon) {
                by_ref.entry(ref_id).or_default().insert(canon);
            }
        }
    }

    let active_canon = active_path
        .canonicalize()
        .map_err(|_| "活动分片不存在".to_string())?;
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut current = Some(active_canon);
    while let Some(path) = current {
        if !visited.insert(path.clone()) {
            return Err("分片血缘存在循环引用".to_string());
        }
        if chain.len() >= MAX_CHAIN_SHARDS {
            return Err("分片链超过安全上限".to_string());
        }
        let first = read_first_record(&path)?;
        let parent_ref = first
            .get("payload")
            .and_then(|p| p.get("history_base"))
            .and_then(|b| b.get("thread_id"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        chain.push(path);
        current = match parent_ref {
            None => None,
            Some(r) => {
                let candidates = by_ref
                    .get(&r)
                    .map(|s| s.iter().collect::<Vec<_>>())
                    .unwrap_or_default();
                if candidates.len() != 1 {
                    return Err("祖先分片缺失或引用不唯一".to_string());
                }
                Some(candidates[0].clone())
            }
        };
    }
    Ok(chain)
}

fn sanitize_detail(raw: &str, known_paths: &[PathBuf]) -> String {
    let mut s = raw.to_string();
    for p in known_paths {
        let mut variants = vec![p.to_string_lossy().into_owned()];
        if let Ok(c) = p.canonicalize() {
            let cs = c.to_string_lossy().into_owned();
            variants.push(cs.clone());
            if let Some(stripped) = cs.strip_prefix(r"\\?\") {
                variants.push(stripped.to_string());
            }
        }
        if let Some(stripped) = variants[0].strip_prefix(r"\\?\") {
            variants.push(stripped.to_string());
        }
        for v in variants {
            if !v.is_empty() {
                s = s.replace(&v, "[dir]");
                if v.contains('\\') {
                    s = s.replace(&v.replace('\\', "/"), "[dir]");
                }
            }
        }
    }
    // 抹掉剩余可能的绝对路径片段与凭据样式 token。
    let win_path = regex::Regex::new(r#"(?i)(?:\\\\\?\\)?[a-z]:\\[^\r\n"']+"#)
        .map(|re| re.replace_all(&s, "[path]").into_owned())
        .unwrap_or(s);
    let cleaned = crate::server::redact_secret_like_tokens(&win_path);
    cleaned.chars().take(180).collect()
}

fn set_private_file_perm(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn validate_inner(
    real_home: &Path,
    thread_id: &str,
    target_provider: &str,
    target_model: &str,
    backend: &dyn ValidationBackend,
    _lock: std::sync::MutexGuard<'_, ()>,
) -> Result<SubagentValidationReport, String> {
    let started_at = rfc3339_now();
    let started = Instant::now();
    let tid = thread_id.trim();
    let tp = target_provider.trim();
    let tm = target_model.trim();
    if tid.is_empty() || tp.is_empty() || tm.is_empty() {
        return Err("任务 ID、目标提供商和目标模型不能为空".to_string());
    }
    if !crate::config::is_provider_model_compatible(tp, tm) {
        return Err("目标提供商与目标模型不兼容".to_string());
    }
    let uuid_id = uuid::Uuid::parse_str(tid)
        .map(|u| u.to_string())
        .map_err(|_| "任务 ID 格式无效".to_string())?;
    let real_home_canon = real_home
        .canonicalize()
        .map_err(|_| "找不到 Codex 主目录".to_string())?;

    let (source_provider_raw, raw_rollout, source_cwd): (Option<String>, String, Option<String>) = {
        let conn = Connection::open_with_flags(
            real_home_canon.join("state_5.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(|_| "无法只读打开源任务索引".to_string())?;
        conn.busy_timeout(Duration::from_secs(3))
            .map_err(|_| "源索引超时设置失败".to_string())?;
        conn.query_row(
            "SELECT model_provider, rollout_path, cwd FROM threads WHERE id = ?1",
            [&uuid_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| "索引中未找到该任务".to_string())?
    };
    let source_provider = source_provider_raw.unwrap_or_default();

    let sessions_root = crate::codex_paths::sessions_dir(&real_home_canon);
    let mut original_files =
        crate::task_center::collect_thread_shard_paths(&real_home_canon, &uuid_id)?;
    original_files.push(real_home_canon.join("state_5.sqlite"));
    original_files.sort();
    original_files.dedup();
    let fingerprints_before = original_file_fingerprints(&original_files);

    let mut records: Vec<(StepId, ValidationStepStatus, Option<String>)> = Vec::new();
    let info = ModelInfo {
        default_provider: tp.to_string(),
        default_model: tm.to_string(),
        available_models: [tm.to_string()].into_iter().collect(),
    };

    let temp_root =
        std::env::temp_dir().join(format!("cxs-subagent-validation-{}", uuid::Uuid::new_v4()));
    let mut known_paths = vec![
        real_home_canon.clone(),
        temp_root.clone(),
        std::env::temp_dir(),
    ];
    if let Some(parent) = temp_root.parent() {
        known_paths.push(parent.to_path_buf());
    }
    if let Some(cwd) = source_cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        known_paths.push(PathBuf::from(cwd));
    }
    let snap_result: Result<(PathBuf, TempHomeGuard), String> = (|| {
        fs::create_dir_all(&temp_root).map_err(|_| "无法创建临时隔离目录".to_string())?;
        let guard = TempHomeGuard {
            path: temp_root.clone(),
        };
        let iso_home = temp_root.join("codex-home");
        let iso_sessions = iso_home.join("sessions");
        let iso_archived = iso_home.join("archived_sessions");
        fs::create_dir_all(&iso_sessions).map_err(|_| "创建隔离 sessions 目录失败".to_string())?;
        fs::create_dir_all(&iso_archived).map_err(|_| "创建隔离归档目录失败".to_string())?;

        let active_path =
            crate::migration::resolve_active_shard_path(&sessions_root, Path::new(&raw_rollout))
                .map_err(|_| "活动分片不可定位".to_string())?;
        let chain = collect_chain_files(&real_home_canon, &active_path)?;
        let roots = crate::codex_paths::all_sessions_dirs(&real_home_canon);

        for shard in &chain {
            let (root, rel_sub) = roots
                .iter()
                .find_map(|r| shard.strip_prefix(r).ok().map(|rel| (r, rel)))
                .ok_or_else(|| "链分片不在会话根内".to_string())?;
            let dst_root = if root.file_name().is_some_and(|n| n == "archived_sessions") {
                &iso_archived
            } else {
                &iso_sessions
            };
            let dst = dst_root.join(rel_sub);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|_| "创建链分片目录失败".to_string())?;
            }
            fs::copy(shard, &dst).map_err(|_| "复制链分片到隔离目录失败".to_string())?;
        }

        backup_sqlite_consistent(
            &real_home_canon.join("state_5.sqlite"),
            &iso_home.join("state_5.sqlite"),
        )?;
        let gs_src = real_home_canon.join(".codex-global-state.sqlite");
        if gs_src.is_file() {
            backup_sqlite_consistent(&gs_src, &iso_home.join(".codex-global-state.sqlite"))?;
        }

        let (active_root_kind, active_rel) = roots
            .iter()
            .find_map(|r| active_path.strip_prefix(r).ok().map(|rel| (r, rel)))
            .ok_or_else(|| "活动分片相对路径计算失败".to_string())?;
        let active_dst = if active_root_kind
            .file_name()
            .is_some_and(|n| n == "archived_sessions")
        {
            iso_archived.join(active_rel)
        } else {
            iso_sessions.join(active_rel)
        };
        {
            let conn = Connection::open(iso_home.join("state_5.sqlite"))
                .map_err(|_| "打开隔离索引数据库失败".to_string())?;
            conn.execute("DELETE FROM threads WHERE id <> ?1", [&uuid_id])
                .map_err(|_| "清理隔离索引无关任务失败".to_string())?;
            conn.execute(
                "UPDATE threads SET rollout_path = ?1 WHERE id = ?2",
                rusqlite::params![active_dst.to_string_lossy(), uuid_id],
            )
            .map_err(|_| "更新隔离索引活动路径失败".to_string())?;
        }

        let config_text = fs::read_to_string(real_home_canon.join("config.toml"))
            .map_err(|_| "无法读取源配置".to_string())?;
        let overridden = isolated_config_text(&config_text, tp, tm);
        let config_dst = iso_home.join("config.toml");
        fs::write(&config_dst, overridden).map_err(|_| "写入隔离配置失败".to_string())?;
        set_private_file_perm(&config_dst);

        let auth_src = real_home_canon.join("auth.json");
        if auth_src.is_file() {
            let auth_dst = iso_home.join("auth.json");
            fs::copy(&auth_src, &auth_dst)
                .map_err(|_| "复制认证上下文到隔离目录失败".to_string())?;
            set_private_file_perm(&auth_dst);
        }

        Ok((iso_home, guard))
    })();

    let (temp_guard, iso_home_opt, failed_at_snapshot) = match snap_result {
        Ok((iso_home, guard)) => {
            backend.after_step(StepId::Snapshot, &iso_home);
            records.push((
                StepId::Snapshot,
                ValidationStepStatus::Passed,
                Some("隔离快照已建立".to_string()),
            ));
            (Some(guard), Some(iso_home), false)
        }
        Err(e) => {
            records.push((
                StepId::Snapshot,
                ValidationStepStatus::Failed,
                Some(sanitize_detail(&e, &known_paths)),
            ));
            (None, None, true)
        }
    };

    let mut failed_early = failed_at_snapshot;
    let mut session: Option<Box<dyn ValidationSession>> = None;

    if let Some(iso_home) = iso_home_opt.as_deref() {
        if failed_early {
            for id in [
                StepId::Preflight,
                StepId::Migrate,
                StepId::Resume,
                StepId::Turn,
            ] {
                records.push((
                    id,
                    ValidationStepStatus::Skipped,
                    Some("前序步骤未通过".to_string()),
                ));
            }
        } else {
            let pre_res: Result<String, String> = (|| {
                let pv = crate::migration::preview(iso_home, &uuid_id, &info)
                    .map_err(|_| "副本迁移预检失败".to_string())?;
                if pv.replay.is_none() {
                    return Err("副本历史回放检查未通过".to_string());
                }
                if source_provider.as_str() != tp {
                    crate::migration::validate_plan_for_target(
                        iso_home,
                        &uuid_id,
                        &source_provider,
                        &info,
                    )
                    .map_err(|_| "目标迁移计划校验未通过".to_string())?;
                } else {
                    return Err("目标提供商与当前提供商相同，无需跨提供商迁移".to_string());
                }
                Ok("副本预检与目标迁移计划校验通过".to_string())
            })();
            match pre_res {
                Ok(msg) => {
                    records.push((StepId::Preflight, ValidationStepStatus::Passed, Some(msg)));
                    backend.after_step(StepId::Preflight, iso_home);
                }
                Err(e) => {
                    records.push((
                        StepId::Preflight,
                        ValidationStepStatus::Failed,
                        Some(sanitize_detail(&e, &known_paths)),
                    ));
                    failed_early = true;
                }
            }

            if !failed_early {
                let guard = || started.elapsed() < TOTAL_BUDGET;
                let mig_res =
                    crate::migration::migrate(iso_home, &uuid_id, &source_provider, &info, &guard);
                match mig_res {
                    Ok(_) if !crate::migration::has_pending_migration(iso_home) => {
                        records.push((
                            StepId::Migrate,
                            ValidationStepStatus::Passed,
                            Some("副本迁移完成且回滚标记已清理".to_string()),
                        ));
                        backend.after_step(StepId::Migrate, iso_home);
                    }
                    Ok(_) => {
                        records.push((
                            StepId::Migrate,
                            ValidationStepStatus::Failed,
                            Some("迁移后存在未清理的回滚标记".to_string()),
                        ));
                        failed_early = true;
                    }
                    Err(e) => {
                        records.push((
                            StepId::Migrate,
                            ValidationStepStatus::Failed,
                            Some(sanitize_detail(&e, &known_paths)),
                        ));
                        failed_early = true;
                    }
                }
            } else {
                records.push((
                    StepId::Migrate,
                    ValidationStepStatus::Skipped,
                    Some("前序步骤未通过".to_string()),
                ));
            }

            if !failed_early {
                match backend.open_resume_session(iso_home, &uuid_id, tm, tp) {
                    Ok(s) => {
                        session = Some(s);
                        records.push((
                            StepId::Resume,
                            ValidationStepStatus::Passed,
                            Some("官方 thread/resume 通过".to_string()),
                        ));
                    }
                    Err(e) => {
                        records.push((
                            StepId::Resume,
                            ValidationStepStatus::Failed,
                            Some(sanitize_detail(&e, &known_paths)),
                        ));
                        failed_early = true;
                    }
                }
                backend.after_step(StepId::Resume, iso_home);
            } else {
                records.push((
                    StepId::Resume,
                    ValidationStepStatus::Skipped,
                    Some("前序步骤未通过".to_string()),
                ));
            }

            if !failed_early {
                if let Some(s) = session.as_mut() {
                    match s.run_turn(&uuid_id, VALIDATION_PROMPT) {
                        Ok(()) => {
                            records.push((
                                StepId::Turn,
                                ValidationStepStatus::Passed,
                                Some("官方 turn/completed 已完成".to_string()),
                            ));
                        }
                        Err(e) => {
                            let detail = if e.contains("超时") || e.contains("timeout") {
                                "官方测试 turn 等待超时".to_string()
                            } else {
                                sanitize_detail(&e, &known_paths)
                            };
                            records.push((
                                StepId::Turn,
                                ValidationStepStatus::Failed,
                                Some(detail),
                            ));
                        }
                    }
                }
                backend.after_step(StepId::Turn, iso_home);
            } else {
                records.push((
                    StepId::Turn,
                    ValidationStepStatus::Skipped,
                    Some("前序步骤未通过".to_string()),
                ));
            }
        }
    }
    for id in [
        StepId::Preflight,
        StepId::Migrate,
        StepId::Resume,
        StepId::Turn,
    ] {
        if !records.iter().any(|(rid, _, _)| *rid == id) {
            records.push((
                id,
                ValidationStepStatus::Skipped,
                Some("前序步骤未通过".to_string()),
            ));
        }
    }
    drop(session);

    let fingerprints_after = original_file_fingerprints(&original_files);
    let original_unchanged = fingerprints_before == fingerprints_after;
    if original_unchanged {
        records.push((
            StepId::Original,
            ValidationStepStatus::Passed,
            Some("原任务 rollout 与索引文件 SHA-256 前后一致".to_string()),
        ));
    } else {
        records.push((
            StepId::Original,
            ValidationStepStatus::Failed,
            Some("原任务文件在验收期间发生变化，请重新验收".to_string()),
        ));
    }

    records.sort_by_key(|(id, _, _)| *id);
    let all_passed = records.len() == 6
        && records
            .iter()
            .all(|(_, status, _)| *status == ValidationStepStatus::Passed);
    let steps = records
        .into_iter()
        .map(|(id, status, detail)| ValidationStep {
            id: id.as_str().to_string(),
            label: id.label().to_string(),
            status,
            detail,
        })
        .collect();
    let finished_at = rfc3339_now();

    drop(temp_guard);

    Ok(SubagentValidationReport {
        thread_id: uuid_id,
        target_provider: tp.to_string(),
        target_model: tm.to_string(),
        status: if all_passed {
            ValidationStepStatus::Passed
        } else {
            ValidationStepStatus::Failed
        },
        can_approve: all_passed,
        original_unchanged,
        started_at,
        finished_at,
        steps,
    })
}

/// 在隔离副本上执行子代理迁移验收。
///
/// 返回 `Err` 仅表示参数无效或已有其他验收正在执行；验收本身未通过时返回
/// `status = failed` 且 `canApprove = false` 的报告。
pub fn validate_subagent_migration(
    real_home: &Path,
    thread_id: &str,
    target_provider: &str,
    target_model: &str,
) -> Result<SubagentValidationReport, String> {
    let codex_exe = crate::appserver::default_install_root()
        .and_then(|root| crate::appserver::find_codex_exe(&root));
    let backend = RealBackend {
        codex_exe,
        extra_envs: Vec::new(),
    };
    run_with_backend(
        real_home,
        thread_id,
        target_provider,
        target_model,
        &backend,
    )
}

fn run_with_backend(
    real_home: &Path,
    thread_id: &str,
    target_provider: &str,
    target_model: &str,
    backend: &dyn ValidationBackend,
) -> Result<SubagentValidationReport, String> {
    let lock = VALIDATION_MUTEX
        .try_lock()
        .map_err(|_| "已有迁移副本验收正在执行，请稍后再试".to_string())?;
    validate_inner(
        real_home,
        thread_id,
        target_provider,
        target_model,
        backend,
        lock,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex as StdMutex};

    fn populate_fixture(
        home: &Path,
        source_provider: &str,
        extra_toml: &str,
    ) -> (PathBuf, String, PathBuf) {
        let root = home.parent().unwrap().to_path_buf();
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let cwd = root.join("work-cwd");
        fs::create_dir_all(&cwd).unwrap();
        let tid = uuid::Uuid::new_v4().to_string();
        let rollout = sessions.join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        let settings = serde_json::json!({
            "model": "source-model",
            "model_provider_id": source_provider,
            "cwd": cwd,
            "reasoning_effort": "medium",
            "approval_policy": "never",
            "approvals_reviewer": "user",
            "permission_profile": {"type": "disabled"},
            "collaboration_mode": {
                "mode": "default",
                "settings": { "model": "source-model", "reasoning_effort": "medium" }
            }
        });
        let lines = [
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
                "payload": {
                    "id": tid, "session_id": tid, "model_provider": source_provider, "cwd": cwd,
                    "timestamp": "2026-01-01T00:00:00Z",
                    "runtime_workspace_roots": [cwd],
                    "originator": "Codex Desktop", "cli_version": "0.179.0",
                    "source": "vscode", "thread_source": "user", "history_mode": "paginated",
                    "base_instructions": {
                        "text": "You are Codex.",
                        "provenance": { "type": "model", "model": "source-model" }
                    }
                }
            }),
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:01Z", "ordinal": 2, "type": "response_item",
                "payload": { "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "private-user-body-xyz" }] }
            }),
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:02Z", "ordinal": 3, "type": "event_msg",
                "payload": {
                    "type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings
                }
            }),
        ];
        let content = lines
            .iter()
            .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
            .collect::<String>();
        fs::write(&rollout, content).unwrap();

        fs::write(
            home.join("config.toml"),
            format!(
                "model_provider = \"{source_provider}\"\nmodel = \"source-model\"\n{extra_toml}"
            ),
        )
        .unwrap();

        let db = Connection::open(home.join("state_5.sqlite")).unwrap();
        let has_threads: bool = db
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'threads'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if !has_threads {
            db.execute_batch(
                "CREATE TABLE threads (
                id TEXT PRIMARY KEY, title TEXT, name TEXT, project_id TEXT, cwd TEXT,
                model_provider TEXT, model TEXT, reasoning_effort TEXT, thread_source TEXT,
                archived INTEGER, created_at INTEGER, updated_at INTEGER, rollout_path TEXT,
                source TEXT, attached_thread_parent_id TEXT
             );",
            )
            .unwrap();
        }
        let cols: BTreeSet<String> = {
            let mut stmt = db.prepare("PRAGMA table_info(threads)").unwrap();
            stmt.query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let candidates = [
            ("id", rusqlite::types::Value::from(tid.clone())),
            (
                "rollout_path",
                rusqlite::types::Value::from(rollout.to_string_lossy().into_owned()),
            ),
            (
                "model_provider",
                rusqlite::types::Value::from(source_provider.to_string()),
            ),
            (
                "model",
                rusqlite::types::Value::from("source-model".to_string()),
            ),
            (
                "reasoning_effort",
                rusqlite::types::Value::from("medium".to_string()),
            ),
            (
                "cwd",
                rusqlite::types::Value::from(cwd.to_string_lossy().into_owned()),
            ),
            (
                "title",
                rusqlite::types::Value::from("synthetic task".to_string()),
            ),
            (
                "thread_source",
                rusqlite::types::Value::from("user".to_string()),
            ),
            ("source", rusqlite::types::Value::from("vscode".to_string())),
            ("archived", rusqlite::types::Value::from(0)),
            ("created_at", rusqlite::types::Value::from(1)),
            ("updated_at", rusqlite::types::Value::from(2)),
            ("created_at_ms", rusqlite::types::Value::from(1000)),
            ("updated_at_ms", rusqlite::types::Value::from(2000)),
            ("recency_at", rusqlite::types::Value::from(2)),
            ("recency_at_ms", rusqlite::types::Value::from(2000)),
            ("tokens_used", rusqlite::types::Value::from(0)),
            ("has_user_event", rusqlite::types::Value::from(0)),
            (
                "sandbox_policy",
                rusqlite::types::Value::from("{\"type\":\"disabled\"}".to_string()),
            ),
            (
                "approval_mode",
                rusqlite::types::Value::from("never".to_string()),
            ),
            (
                "history_mode",
                rusqlite::types::Value::from("paginated".to_string()),
            ),
        ];
        let chosen: Vec<_> = candidates
            .into_iter()
            .filter(|(k, _)| cols.contains(*k))
            .collect();
        let names: Vec<&str> = chosen.iter().map(|(k, _)| *k).collect();
        let placeholders: Vec<String> = (1..=chosen.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "INSERT INTO threads ({}) VALUES ({})",
            names.join(", "),
            placeholders.join(", ")
        );
        db.execute(
            &sql,
            rusqlite::params_from_iter(chosen.into_iter().map(|(_, v)| v)),
        )
        .unwrap();
        (home.to_path_buf(), tid, rollout)
    }

    fn fixture_with(
        source_provider: &str,
        extra_toml: &str,
    ) -> (tempfile::TempDir, PathBuf, String, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("codex-home");
        let (home, tid, rollout) = populate_fixture(&home, source_provider, extra_toml);
        (tmp, home, tid, rollout)
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, String, PathBuf) {
        fixture_with(
            "custom",
            "[model_providers.custom]\nname = \"loop\"\nbase_url = \"http://127.0.0.1:9/v1\"\nwire_api = \"responses\"\n",
        )
    }

    #[derive(Default)]
    struct FakeBackend {
        resume_err: Option<String>,
        turn_err: Option<String>,
        temp_dirs: Arc<StdMutex<Vec<PathBuf>>>,
        after_hook: Option<Arc<HookFn>>,
        observed_config: Arc<StdMutex<Vec<String>>>,
        observed_resume: Arc<StdMutex<Vec<(String, String, String)>>>,
    }

    type HookFn = dyn Fn(StepId, &Path) + Send + Sync;

    struct FakeSession {
        turn_err: Option<String>,
        expected_thread_id: String,
    }

    impl ValidationSession for FakeSession {
        fn run_turn(&mut self, thread_id: &str, prompt: &str) -> Result<(), String> {
            assert_eq!(thread_id, self.expected_thread_id);
            assert_eq!(prompt, VALIDATION_PROMPT);
            match &self.turn_err {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            }
        }
    }

    impl ValidationBackend for FakeBackend {
        fn open_resume_session(
            &self,
            iso_home: &Path,
            thread_id: &str,
            model: &str,
            provider: &str,
        ) -> Result<Box<dyn ValidationSession>, String> {
            self.temp_dirs.lock().unwrap().push(iso_home.to_path_buf());
            self.observed_resume.lock().unwrap().push((
                thread_id.to_string(),
                model.to_string(),
                provider.to_string(),
            ));
            if let Ok(text) = fs::read_to_string(iso_home.join("config.toml")) {
                self.observed_config.lock().unwrap().push(text);
            }
            match &self.resume_err {
                Some(e) => Err(e.clone()),
                None => Ok(Box::new(FakeSession {
                    turn_err: self.turn_err.clone(),
                    expected_thread_id: thread_id.to_string(),
                })),
            }
        }

        fn after_step(&self, step: StepId, iso_home: &Path) {
            self.temp_dirs.lock().unwrap().push(iso_home.to_path_buf());
            if let Some(hook) = &self.after_hook {
                hook(step, iso_home);
            }
        }
    }

    fn run_val(
        real_home: &Path,
        thread_id: &str,
        tp: &str,
        tm: &str,
        backend: &dyn ValidationBackend,
    ) -> Result<SubagentValidationReport, String> {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        run_with_backend(real_home, thread_id, tp, tm, backend)
    }

    fn assert_all_temp_dirs_cleaned(dirs: &[PathBuf]) {
        for d in dirs {
            assert!(!d.exists(), "临时目录未清理：{d:?}");
        }
    }

    fn step_status(report: &SubagentValidationReport, id: &str) -> ValidationStepStatus {
        report
            .steps
            .iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("缺少步骤 {id}"))
            .status
    }

    #[test]
    fn passes_six_steps_and_binds_target_without_touching_source() {
        let (_tmp, home, tid, rollout) = fixture();
        let source_bytes_before = fs::read(&rollout).unwrap();
        let backend = FakeBackend::default();
        let report = run_val(&home, &tid, "openai", "target-model-x", &backend).unwrap();

        assert_eq!(report.status, ValidationStepStatus::Passed, "{report:?}");
        assert!(report.can_approve);
        assert!(report.original_unchanged);
        assert_eq!(report.thread_id, tid);
        assert_eq!(report.target_provider, "openai");
        assert_eq!(report.target_model, "target-model-x");
        assert_eq!(report.steps.len(), 6);
        let expected_ids = [
            "snapshot",
            "preflight",
            "migrate",
            "resume",
            "turn",
            "original",
        ];
        for (step, expected) in report.steps.iter().zip(expected_ids) {
            assert_eq!(step.id, expected);
            assert_eq!(step.status, ValidationStepStatus::Passed);
        }
        assert!(report.started_at.ends_with('Z'));
        assert!(report.started_at.parse::<jiff::Timestamp>().is_ok());
        assert!(report.finished_at.parse::<jiff::Timestamp>().is_ok());

        assert_eq!(fs::read(&rollout).unwrap(), source_bytes_before);
        let db_row: (String, String) = {
            let c = Connection::open(home.join("state_5.sqlite")).unwrap();
            c.query_row("SELECT model_provider, model FROM threads", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap()
        };
        assert_eq!(db_row, ("custom".to_string(), "source-model".to_string()));

        let resume_args = backend.observed_resume.lock().unwrap();
        assert_eq!(
            resume_args.as_slice(),
            &[(
                tid.clone(),
                "target-model-x".to_string(),
                "openai".to_string()
            )]
        );
        let json = serde_json::to_value(&report).unwrap();
        let obj = json.as_object().unwrap();
        for key in [
            "threadId",
            "targetProvider",
            "targetModel",
            "status",
            "canApprove",
            "originalUnchanged",
            "startedAt",
            "finishedAt",
            "steps",
        ] {
            assert!(obj.contains_key(key), "缺少 camelCase 字段 {key}");
        }
        for snake in [
            "thread_id",
            "target_provider",
            "can_approve",
            "original_unchanged",
        ] {
            assert!(!obj.contains_key(snake), "不应出现 snake_case 字段 {snake}");
        }
        assert_eq!(obj.get("status").and_then(|v| v.as_str()), Some("passed"));
        assert_eq!(obj.get("canApprove").and_then(|v| v.as_bool()), Some(true));
        let step0 = obj["steps"][0].as_object().unwrap();
        for k in ["id", "label", "status", "detail"] {
            assert!(step0.contains_key(k));
        }
        assert_eq!(step0.get("status").and_then(|v| v.as_str()), Some("passed"));

        let configs = backend.observed_config.lock().unwrap();
        assert_eq!(configs.len(), 1);
        assert!(configs[0].contains("model_provider = \"openai\""));
        assert!(configs[0].contains("model = \"target-model-x\""));
        let dirs = backend.temp_dirs.lock().unwrap();
        assert!(!dirs.is_empty());
        assert_all_temp_dirs_cleaned(&dirs);
    }

    #[test]
    fn preflight_failure_skips_following_steps_and_cleans_temp() {
        let (_tmp, home, tid, rollout) = fixture();
        let content = fs::read_to_string(&rollout).unwrap();
        fs::write(&rollout, content.trim_end()).unwrap();

        let backend = FakeBackend::default();
        let report = run_val(&home, &tid, "openai", "target-x", &backend).unwrap();
        assert_eq!(report.status, ValidationStepStatus::Failed);
        assert!(!report.can_approve);
        assert_eq!(
            step_status(&report, "snapshot"),
            ValidationStepStatus::Passed
        );
        assert_eq!(
            step_status(&report, "preflight"),
            ValidationStepStatus::Failed
        );
        for id in ["migrate", "resume", "turn"] {
            assert_eq!(step_status(&report, id), ValidationStepStatus::Skipped);
        }
        assert_eq!(
            step_status(&report, "original"),
            ValidationStepStatus::Passed
        );
        assert!(report.original_unchanged);
        assert_all_temp_dirs_cleaned(&backend.temp_dirs.lock().unwrap());
    }

    #[test]
    fn migration_failure_after_preflight_is_reported_not_claimed_passed() {
        let (_tmp, home, tid, _rollout) = fixture();
        let backend = FakeBackend {
            after_hook: Some(Arc::new(|step, iso_home| {
                if step == StepId::Preflight {
                    let c = Connection::open(iso_home.join("state_5.sqlite")).unwrap();
                    c.execute("UPDATE threads SET model = 'mutated-isolated'", [])
                        .unwrap();
                }
            })),
            ..Default::default()
        };
        let report = run_val(&home, &tid, "openai", "target-x", &backend).unwrap();
        assert_eq!(
            step_status(&report, "preflight"),
            ValidationStepStatus::Passed
        );
        assert_eq!(
            step_status(&report, "migrate"),
            ValidationStepStatus::Failed
        );
        for id in ["resume", "turn"] {
            assert_eq!(step_status(&report, id), ValidationStepStatus::Skipped);
        }
        assert_eq!(report.status, ValidationStepStatus::Failed);
        assert!(!report.can_approve);
        assert!(
            report.original_unchanged,
            "只修改隔离副本不得判定原任务变化"
        );
        assert_all_temp_dirs_cleaned(&backend.temp_dirs.lock().unwrap());
    }

    #[test]
    fn resume_v2_rejection_fails_resume_and_skips_turn() {
        let (_tmp, home, tid, _rollout) = fixture();
        let backend = FakeBackend {
            resume_err: Some("官方拒绝单独恢复该 multi-agent v2 子代理".to_string()),
            ..Default::default()
        };
        let report = run_val(&home, &tid, "openai", "target-x", &backend).unwrap();
        assert_eq!(step_status(&report, "resume"), ValidationStepStatus::Failed);
        assert_eq!(step_status(&report, "turn"), ValidationStepStatus::Skipped);
        assert_eq!(report.status, ValidationStepStatus::Failed);
        assert!(!report.can_approve);
        assert_all_temp_dirs_cleaned(&backend.temp_dirs.lock().unwrap());
    }

    #[test]
    fn turn_rejection_fails_turn_and_sets_can_approve_false() {
        let (_tmp, home, tid, _rollout) = fixture();
        let backend = FakeBackend {
            turn_err: Some("官方 turn 未完成（状态：failed）".to_string()),
            ..Default::default()
        };
        let report = run_val(&home, &tid, "openai", "target-x", &backend).unwrap();
        assert_eq!(step_status(&report, "resume"), ValidationStepStatus::Passed);
        assert_eq!(step_status(&report, "turn"), ValidationStepStatus::Failed);
        assert_eq!(
            step_status(&report, "original"),
            ValidationStepStatus::Passed
        );
        assert_eq!(report.status, ValidationStepStatus::Failed);
        assert!(!report.can_approve);
        assert_all_temp_dirs_cleaned(&backend.temp_dirs.lock().unwrap());
    }

    #[test]
    fn original_mutation_during_validation_forces_failure() {
        let (_tmp, home, tid, rollout) = fixture();
        let backend = FakeBackend {
            after_hook: Some(Arc::new(move |step, _iso| {
                if step == StepId::Turn {
                    fs::write(
                        &rollout,
                        format!("{}\n", fs::read_to_string(&rollout).unwrap()),
                    )
                    .unwrap();
                }
            })),
            ..Default::default()
        };
        let report = run_val(&home, &tid, "openai", "target-x", &backend).unwrap();
        for id in ["snapshot", "preflight", "migrate", "resume", "turn"] {
            assert_eq!(step_status(&report, id), ValidationStepStatus::Passed);
        }
        assert_eq!(
            step_status(&report, "original"),
            ValidationStepStatus::Failed
        );
        assert!(!report.original_unchanged);
        assert!(!report.can_approve);
        assert_eq!(report.status, ValidationStepStatus::Failed);
        let detail = report
            .steps
            .iter()
            .find(|s| s.id == "original")
            .and_then(|s| s.detail.as_deref())
            .unwrap_or("");
        assert!(detail.contains("重新验收"));
        assert_all_temp_dirs_cleaned(&backend.temp_dirs.lock().unwrap());
    }

    #[test]
    fn report_never_leaks_paths_secrets_prompt_or_user_body() {
        let (_tmp, home, tid, _rollout) = fixture();
        let canonical_home = home.canonicalize().unwrap().to_string_lossy().into_owned();
        fs::write(
            home.join("auth.json"),
            r#"{"token":"sk-secret-auth-value"}"#,
        )
        .unwrap();
        let secret_err = format!(
            "Bearer sk-secret-auth-value error at {}/auth.json",
            home.to_string_lossy()
        );
        let backend = FakeBackend {
            resume_err: Some(secret_err),
            ..Default::default()
        };
        let report = run_val(&home, &tid, "openai", "target-x", &backend).unwrap();
        let serialized = serde_json::to_string(&report).unwrap();
        for forbidden in [
            "sk-secret-auth-value",
            "private-user-body-xyz",
            VALIDATION_PROMPT,
            &home.to_string_lossy(),
            &canonical_home,
            "cxs-subagent-validation-",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "报告泄漏了禁用内容：{forbidden}"
            );
        }
        assert!(!report.can_approve);
        assert_all_temp_dirs_cleaned(&backend.temp_dirs.lock().unwrap());
    }

    #[test]
    fn auth_file_only_copied_into_temp_and_removed_after_failure() {
        let (_tmp, home, tid, _rollout) = fixture();
        fs::write(home.join("auth.json"), "SYNTHETIC-AUTH-BYTES").unwrap();
        let check_auth = Arc::new(StdMutex::new(false));
        let check_clone = check_auth.clone();
        let backend = FakeBackend {
            resume_err: Some("resume fail".to_string()),
            after_hook: Some(Arc::new(move |step, iso_home| {
                if step == StepId::Snapshot {
                    let copied = fs::read_to_string(iso_home.join("auth.json")).unwrap_or_default();
                    *check_clone.lock().unwrap() = copied == "SYNTHETIC-AUTH-BYTES";
                }
            })),
            ..Default::default()
        };
        let report = run_val(&home, &tid, "openai", "target-x", &backend).unwrap();
        assert!(!report.can_approve);
        assert!(
            *check_auth.lock().unwrap(),
            "验收期间隔离目录内应有复制的认证文件"
        );
        assert_eq!(
            fs::read_to_string(home.join("auth.json")).unwrap(),
            "SYNTHETIC-AUTH-BYTES"
        );
        assert_all_temp_dirs_cleaned(&backend.temp_dirs.lock().unwrap());
    }

    #[test]
    fn mutex_blocks_second_validation_until_first_releases() {
        let _serial = crate::MIGRATION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_tmp, home, tid, _rollout) = fixture();
        let held = VALIDATION_MUTEX.try_lock().unwrap();
        let backend = FakeBackend::default();
        let err = run_with_backend(&home, &tid, "openai", "target-x", &backend).unwrap_err();
        assert!(err.contains("正在执行"));
        let pub_err = validate_subagent_migration(&home, &tid, "openai", "target-x").unwrap_err();
        assert!(pub_err.contains("正在执行"));
        drop(held);
        let ok = run_with_backend(&home, &tid, "openai", "target-x", &backend).unwrap();
        assert_eq!(ok.status, ValidationStepStatus::Passed);
    }

    #[test]
    fn invalid_arguments_return_err_without_touching_files() {
        let (_tmp, home, tid, rollout) = fixture();
        let before = fs::read(&rollout).unwrap();
        assert!(run_val(&home, "not-a-uuid", "openai", "m", &FakeBackend::default()).is_err());
        assert!(run_val(
            &home,
            &tid,
            "halcyon",
            "not-hcy-model",
            &FakeBackend::default()
        )
        .is_err());
        assert!(run_val(&home, &tid, "", "m", &FakeBackend::default()).is_err());
        assert_eq!(fs::read(&rollout).unwrap(), before);
    }

    #[test]
    fn turn_timeout_is_reported_as_failed_with_fixed_detail() {
        let (_tmp, home, tid, _rollout) = fixture();
        let backend = FakeBackend {
            turn_err: Some("等待官方 turn/completed 超时".to_string()),
            ..Default::default()
        };
        let report = run_val(&home, &tid, "openai", "target-x", &backend).unwrap();
        assert_eq!(step_status(&report, "turn"), ValidationStepStatus::Failed);
        let detail = report
            .steps
            .iter()
            .find(|s| s.id == "turn")
            .and_then(|s| s.detail.as_deref())
            .unwrap_or("");
        assert_eq!(detail, "官方测试 turn 等待超时");
        assert_eq!(report.status, ValidationStepStatus::Failed);
        assert!(!report.can_approve);
        assert!(report.original_unchanged);
        assert_all_temp_dirs_cleaned(&backend.temp_dirs.lock().unwrap());
    }

    #[test]
    fn snapshot_failure_cleans_partial_temp_and_skips_downstream() {
        let (_tmp, home, tid, rollout) = fixture();
        // 写入引用不存在父分片的 history_base，触发链解析 fail closed。
        let raw = fs::read_to_string(&rollout).unwrap();
        let mut first: serde_json::Value =
            serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        first["payload"]["history_base"] = serde_json::json!({
            "thread_id": uuid::Uuid::new_v4().to_string(),
            "end_byte_offset": 10,
            "end_ordinal_exclusive": 1
        });
        let mut lines: Vec<&str> = raw.lines().collect();
        let first_owned = serde_json::to_string(&first).unwrap();
        let rest = lines.split_off(1).join("\n");
        fs::write(&rollout, format!("{first_owned}\n{rest}\n")).unwrap();

        let before = fs::read(&rollout).unwrap();
        let backend = FakeBackend::default();
        let report = run_val(&home, &tid, "openai", "target-x", &backend).unwrap();
        assert_eq!(
            step_status(&report, "snapshot"),
            ValidationStepStatus::Failed
        );
        for id in ["preflight", "migrate", "resume", "turn"] {
            assert_eq!(step_status(&report, id), ValidationStepStatus::Skipped);
        }
        assert_eq!(
            step_status(&report, "original"),
            ValidationStepStatus::Passed
        );
        assert_eq!(report.status, ValidationStepStatus::Failed);
        assert!(!report.can_approve);
        assert!(report.original_unchanged);
        assert_eq!(fs::read(&rollout).unwrap(), before);
        assert!(backend.temp_dirs.lock().unwrap().is_empty());
        // 快照失败时 temp_root 根目录也不应残留。
        // 直接验证 TempHomeGuard 在 Drop 时清理已部分填充的目录。
        let probe_root =
            std::env::temp_dir().join(format!("cxs-subagent-validation-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(probe_root.join("nested")).unwrap();
        fs::write(probe_root.join("nested").join("partial.txt"), b"x").unwrap();
        drop(TempHomeGuard {
            path: probe_root.clone(),
        });
        assert!(
            !probe_root.exists(),
            "TempHomeGuard 必须清理部分写入的临时目录"
        );
    }

    #[test]
    fn isolated_snapshot_prunes_other_threads_profile_mcp_and_hooks() {
        let extra = "profile = \"alt\"\n[profiles.alt]\nmodel_provider = \"wrong-prov\"\nmodel = \"wrong-model\"\n[mcp_servers.dummy]\ncommand = \"nonexistent-mcp-binary\"\n[mcp_servers.dummy.env]\nTOKEN = \"mcp-secret\"\n[hooks.pre]\ncommand = \"nonexistent-hook\"\n";
        let (_tmp, home, tid, _rollout) = fixture_with("custom", extra);
        let other_tid = uuid::Uuid::new_v4().to_string();
        {
            let db = Connection::open(home.join("state_5.sqlite")).unwrap();
            db.execute(
                "INSERT INTO threads (id, rollout_path, model_provider, model, cwd, reasoning_effort, archived) VALUES (?1, ?2, 'custom', 'source-model', ?3, 'medium', 0)",
                rusqlite::params![other_tid, home.join("sessions").join(format!("rollout-{other_tid}.jsonl")).to_string_lossy(), home.to_string_lossy()],
            ).unwrap();
        }
        let source_cfg_before = fs::read_to_string(home.join("config.toml")).unwrap();
        let saw_clean_iso = Arc::new(StdMutex::new(false));
        let saw_clone = saw_clean_iso.clone();
        let backend = FakeBackend {
            after_hook: Some(Arc::new(move |step, iso_home| {
                if step == StepId::Snapshot {
                    let cfg = fs::read_to_string(iso_home.join("config.toml")).unwrap();
                    let top_part = cfg.split("\n[").next().unwrap_or("").to_string();
                    let db = Connection::open(iso_home.join("state_5.sqlite")).unwrap();
                    let ids: Vec<String> = db
                        .prepare("SELECT id FROM threads")
                        .unwrap()
                        .query_map([], |r| r.get(0))
                        .unwrap()
                        .map(|r| r.unwrap())
                        .collect();
                    *saw_clone.lock().unwrap() = ids.len() == 1
                        && ids[0] != other_tid
                        && top_part.contains("model_provider = \"openai\"")
                        && top_part.contains("model = \"target-model-x\"")
                        && !top_part.contains("profile")
                        && !cfg.contains("[mcp_servers")
                        && !cfg.contains("nonexistent-mcp-binary")
                        && !cfg.contains("mcp-secret")
                        && !cfg.contains("nonexistent-hook");
                }
            })),
            ..Default::default()
        };
        // 用闭包外部目标 tid 校验，避免辅助函数引入。
        let report = run_val(&home, &tid, "openai", "target-model-x", &backend).unwrap();
        assert_eq!(report.status, ValidationStepStatus::Passed, "{report:?}");
        assert!(*saw_clean_iso.lock().unwrap());
        assert_eq!(
            fs::read_to_string(home.join("config.toml")).unwrap(),
            source_cfg_before
        );
        let src_db = Connection::open(home.join("state_5.sqlite")).unwrap();
        let src_count: i64 = src_db
            .query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))
            .unwrap();
        assert_eq!(src_count, 2, "源索引中的其他任务不能被删除");
    }

    #[test]
    #[ignore = "显式运行：需要本机捆绑 codex.exe 与本地回环 mock 上游（不访问真实上游）"]
    fn real_appserver_turn_completes_with_local_mock_upstream_on_synthetic_task() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};

        let Some(codex_exe) = crate::appserver::default_install_root()
            .and_then(|root| crate::appserver::find_codex_exe(&root))
        else {
            eprintln!("未找到本机捆绑 codex.exe，跳过真实隔离验收测试");
            return;
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let models_seen = Arc::new(StdMutex::new(Vec::<String>::new()));
        let models_bg = models_seen.clone();

        let server_thread = std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("设置非阻塞监听失败");
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let mut stream = stream;
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        let mut content_len = 0usize;
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                break;
                            }
                            if let Some(v) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; content_len];
                        std::io::Read::read_exact(&mut reader, &mut body).ok();
                        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) {
                            if let Some(m) = v.get("model").and_then(|m| m.as_str()) {
                                models_bg.lock().unwrap().push(m.to_string());
                            }
                        }
                        let out_item = serde_json::json!({
                            "type": "message", "id": "msg_loop1", "role": "assistant",
                            "status": "completed",
                            "content": [{ "type": "output_text", "text": "OK", "annotations": [] }]
                        });
                        let resp_obj = serde_json::json!({
                            "id": "resp_loop1", "object": "response",
                            "created_at": 1_700_000_000, "status": "completed",
                            "model": "loop-model", "output": [out_item],
                            "usage": { "input_tokens": 10, "output_tokens": 2, "total_tokens": 12 }
                        });
                        let events = [
                            (
                                "response.created",
                                serde_json::json!({"type":"response.created","response":{"id":"resp_loop1","object":"response","status":"in_progress","model":"loop-model","output":[]}}),
                            ),
                            (
                                "response.output_item.added",
                                serde_json::json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_loop1","role":"assistant","status":"in_progress","content":[]}}),
                            ),
                            (
                                "response.content_part.added",
                                serde_json::json!({"type":"response.content_part.added","item_id":"msg_loop1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
                            ),
                            (
                                "response.output_text.delta",
                                serde_json::json!({"type":"response.output_text.delta","item_id":"msg_loop1","output_index":0,"content_index":0,"delta":"OK"}),
                            ),
                            (
                                "response.output_text.done",
                                serde_json::json!({"type":"response.output_text.done","item_id":"msg_loop1","output_index":0,"content_index":0,"text":"OK"}),
                            ),
                            (
                                "response.content_part.done",
                                serde_json::json!({"type":"response.content_part.done","item_id":"msg_loop1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"OK","annotations":[]}}),
                            ),
                            (
                                "response.output_item.done",
                                serde_json::json!({"type":"response.output_item.done","output_index":0,"item":out_item}),
                            ),
                            (
                                "response.completed",
                                serde_json::json!({"type":"response.completed","response":resp_obj}),
                            ),
                        ];
                        let mut payload = String::new();
                        for (ev, data) in events {
                            payload.push_str(&format!("event: {ev}\ndata: {data}\n\n"));
                        }
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break,
                }
            }
        });

        let extra = format!(
            "[model_providers.loopcustom]\nname = \"loop\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nwire_api = \"responses\"\n"
        );
        // 先用官方 app-server 在全新临时 CODEX_HOME 初始化真实 schema（含 _sqlx_migrations），
        // 再写入纯合成分片与任务行，不复制任何真实用户数据库。
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("codex-home");
        fs::create_dir_all(&home).unwrap();
        {
            let home_str = home.to_string_lossy().into_owned();
            let init_client = AppServerClient::spawn_with_env(
                &codex_exe,
                &home,
                &[
                    ("CODEX_HOME".to_string(), home_str.clone()),
                    ("HOME".to_string(), home_str),
                    (
                        "OPENAI_API_KEY".to_string(),
                        "sk-loopback-dummy".to_string(),
                    ),
                ],
            )
            .expect("初始化官方隔离 state schema 失败");
            drop(init_client);
        }
        assert!(home.join("state_5.sqlite").is_file());
        let (_home_unused, tid, _rollout) = populate_fixture(&home, "openai", &extra);
        let _tmp = tmp;
        struct TrackingReal {
            inner: RealBackend,
            temp_dirs: Arc<StdMutex<Vec<PathBuf>>>,
        }
        impl ValidationBackend for TrackingReal {
            fn open_resume_session(
                &self,
                iso_home: &Path,
                thread_id: &str,
                model: &str,
                provider: &str,
            ) -> Result<Box<dyn ValidationSession>, String> {
                self.temp_dirs.lock().unwrap().push(iso_home.to_path_buf());
                self.inner
                    .open_resume_session(iso_home, thread_id, model, provider)
            }
        }
        let backend = TrackingReal {
            inner: RealBackend {
                codex_exe: Some(codex_exe),
                extra_envs: vec![(
                    "OPENAI_API_KEY".to_string(),
                    "sk-loopback-dummy".to_string(),
                )],
            },
            temp_dirs: Arc::new(StdMutex::new(Vec::new())),
        };
        let report = run_val(&home, &tid, "loopcustom", "target-model-x", &backend).unwrap();
        stop.store(true, Ordering::SeqCst);
        let _ = server_thread.join();

        assert_eq!(
            report.status,
            ValidationStepStatus::Passed,
            "真实隔离验收失败，步骤：{:#?}",
            report.steps
        );
        assert!(report.can_approve);
        assert!(report.original_unchanged);
        assert!(models_seen
            .lock()
            .unwrap()
            .iter()
            .any(|m| m == "target-model-x"));
        assert_all_temp_dirs_cleaned(&backend.temp_dirs.lock().unwrap());
    }
}
