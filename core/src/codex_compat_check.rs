//! Codex 兼容自检（纯只读、零网络、零外部进程、脱敏可复制）。
//!
//! 轻量探测 Codex 桌面端版本以及 5 项本地结构兼容性：
//! 1. `sqlite_schema`：未知新主库与核心表关键列；
//! 2. `global_state`：全局状态库/JSON 预期键与未知新库；
//! 3. `rollout_format`：会话分片扩展名与索引路径可解析率；
//! 4. `integration_config`：Halcyon 聚合配置接入状态（未接入不算结构漂移）；
//! 5. `record_schema_sample`：抽样最近分片的顶层记录类型与检查点字段。
//!
//! `redacted_summary` 严禁包含本机绝对路径、用户名、真实线程 ID、对话正文或凭据。

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::global_state::{self, WritableRootsBackend};
use crate::model_repair::GUARDIAN_REVIEW_SOURCE;
use crate::repair::{is_compressed_shard, is_rollout_shard};

const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_WALK_ENTRIES: usize = 50_000;
const MAX_DB_PATH_CHECKS: usize = 2_000;
const MAX_SAMPLE_SHARDS: usize = 5;
const MAX_SAMPLE_LINES: usize = 10_000;
const MAX_SAMPLE_BYTES: u64 = 32 * 1024 * 1024;

const REQUIRED_THREAD_COLUMNS: &[&str] = &[
    "rollout_path",
    "model_provider",
    "model",
    "cwd",
    "reasoning_effort",
    "project_id",
    "thread_source",
    "archived",
];

const KNOWN_RECORD_TYPES: &[&str] = &[
    "session_meta",
    "response_item",
    "compacted",
    "event_msg",
    "turn_context",
    "world_state",
    "token_usage_record",
    "security_risk_score",
    "dynamic_tools_updated",
    "inter_agent_communication_metadata",
];

const KNOWN_COMPACTED_KEYS: &[&str] = &[
    "message",
    "replacement_history",
    "replacement_history_metadata",
    "mcp_resource_origins",
    "first_window_id",
    "previous_window_id",
    "window_id",
    "window_number",
    "compaction_response_id",
    "latest_token_usage_record",
];

const COMPLEX_COMPACTED_KEYS: &[&str] =
    &["retained_context", "guardian_history", "resume_metadata"];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum CompatStatus {
    Ok,
    Warn,
    Error,
}

impl CompatStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckItem {
    pub id: String,
    pub title: String,
    pub status: CompatStatus,
    pub summary: String,
    /// `true` 表示 Codex 升级/结构漂移；`false` 表示配置尚未接入等常规提示。
    pub is_drift: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompatReport {
    pub halcyon_version: String,
    pub codex_version: String,
    pub checked_at: String,
    pub overall: CompatStatus,
    pub drift_count: usize,
    pub items: Vec<CheckItem>,
    pub redacted_summary: String,
}

/// 轻量只读识别 Codex 版本（绝不启动 `codex.exe`）。
pub fn detect_codex_version(codex_home: &Path) -> String {
    #[cfg(windows)]
    let packages_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("Packages"));
    #[cfg(not(windows))]
    let packages_dir: Option<PathBuf> = None;
    detect_codex_version_in(codex_home, packages_dir.as_deref())
}

fn detect_codex_version_in(codex_home: &Path, packages_dir: Option<&Path>) -> String {
    if let Some(pkg_root) = packages_dir {
        if let Some(ver) = detect_version_from_packages(pkg_root) {
            return ver;
        }
    }
    if let Some(ver) = detect_version_from_json(&codex_home.join("version.json")) {
        return ver;
    }
    "unknown".to_string()
}

fn detect_version_from_packages(packages_dir: &Path) -> Option<String> {
    let entries = fs::read_dir(packages_dir).ok()?;
    let mut best: Option<(Vec<u64>, String)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(raw) = name.strip_prefix("OpenAI.CodexPrimaryRuntime.v") else {
            continue;
        };
        let raw = raw.split('_').next().unwrap_or(raw);
        let Ok(parts) = raw
            .split(['-', '.'])
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<u64>())
            .collect::<Result<Vec<_>, _>>()
        else {
            continue;
        };
        if parts.is_empty() {
            continue;
        }
        let normalized = parts
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(".");
        if best.as_ref().is_none_or(|(prev, _)| parts > *prev) {
            best = Some((parts, normalized));
        }
    }
    best.map(|(_, s)| s)
}

fn detect_version_from_json(path: &Path) -> Option<String> {
    let raw = read_text_limited(path, 64 * 1024)?;
    let val: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    val.get("version")
        .or_else(|| val.get("latest_version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .filter(|s| {
            s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        })
        .map(str::to_string)
}

/// 执行全部 5 项只读兼容自检，生成脱敏报告。
pub fn run_check(codex_home: &Path, halcyon_version: &str) -> CompatReport {
    #[cfg(windows)]
    let packages_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("Packages"));
    #[cfg(not(windows))]
    let packages_dir: Option<PathBuf> = None;
    run_check_with_packages(codex_home, packages_dir.as_deref(), halcyon_version)
}

fn run_check_with_packages(
    codex_home: &Path,
    packages_dir: Option<&Path>,
    halcyon_version: &str,
) -> CompatReport {
    let codex_version = detect_codex_version_in(codex_home, packages_dir);
    let checked_at = jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S").to_string();
    let items = vec![
        check_sqlite_schema(codex_home),
        check_global_state(codex_home),
        check_rollout_format(codex_home),
        check_integration_config(codex_home),
        check_record_schema_sample(codex_home),
    ];
    let overall = items
        .iter()
        .map(|i| i.status)
        .max()
        .unwrap_or(CompatStatus::Ok);
    let drift_count = items
        .iter()
        .filter(|i| i.is_drift && i.status != CompatStatus::Ok)
        .count();
    let redacted_summary = build_redacted_summary(
        halcyon_version,
        &codex_version,
        &checked_at,
        overall,
        drift_count,
        &items,
    );
    CompatReport {
        halcyon_version: halcyon_version.to_string(),
        codex_version,
        checked_at,
        overall,
        drift_count,
        items,
        redacted_summary,
    }
}

fn build_redacted_summary(
    halcyon_version: &str,
    codex_version: &str,
    checked_at: &str,
    overall: CompatStatus,
    drift_count: usize,
    items: &[CheckItem],
) -> String {
    let mut lines = Vec::with_capacity(items.len() + 3);
    lines.push(format!(
        "Codex Switch {halcyon_version} | Codex {codex_version} | {checked_at}"
    ));
    lines.push(format!(
        "overall={} drift_count={drift_count}",
        overall.as_str()
    ));
    for item in items {
        let drift_flag = if item.is_drift && item.status != CompatStatus::Ok {
            " [drift]"
        } else {
            ""
        };
        lines.push(format!(
            "- {} [{}]{}: {}",
            item.id,
            item.status.as_str(),
            drift_flag,
            item.summary
        ));
    }
    lines.join("\n")
}

fn read_text_limited(path: &Path, max_bytes: u64) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn open_ro(path: &Path) -> Option<Connection> {
    if !path.is_file() {
        return None;
    }
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
}

fn table_columns(conn: &Connection, table: &str) -> HashSet<String> {
    conn.prepare(&format!("PRAGMA table_info({table})"))
        .and_then(|mut stmt| {
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            Ok(rows.flatten().collect())
        })
        .unwrap_or_default()
}

fn check_sqlite_schema(codex_home: &Path) -> CheckItem {
    let mut newer_state = Vec::new();
    let mut newer_history = Vec::new();
    if let Ok(entries) = fs::read_dir(codex_home) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(n) = name
                .strip_prefix("state_")
                .and_then(|s| s.strip_suffix(".sqlite"))
                .and_then(|s| s.parse::<u32>().ok())
            {
                if n > 5 {
                    newer_state.push(format!("state_{n}.sqlite"));
                }
            }
            if let Some(n) = name
                .strip_prefix("thread_history_")
                .and_then(|s| s.strip_suffix(".sqlite"))
                .and_then(|s| s.parse::<u32>().ok())
            {
                if n > 1 {
                    newer_history.push(format!("thread_history_{n}.sqlite"));
                }
            }
        }
    }
    newer_state.sort();
    newer_history.sort();

    if !newer_state.is_empty() || !newer_history.is_empty() {
        let mut found = newer_state;
        found.extend(newer_history);
        return CheckItem {
            id: "sqlite_schema".into(),
            title: "数据库结构".into(),
            status: CompatStatus::Error,
            summary: format!(
                "检测到未知新版本主库：{}（离线写入已自动回退/保护）",
                found.join("、")
            ),
            is_drift: true,
        };
    }

    let state_db = codex_home.join("state_5.sqlite");
    let Some(conn) = open_ro(&state_db) else {
        return CheckItem {
            id: "sqlite_schema".into(),
            title: "数据库结构".into(),
            status: CompatStatus::Warn,
            summary: "未找到 state_5.sqlite（若为全新环境可忽略）".into(),
            is_drift: false,
        };
    };
    let cols = table_columns(&conn, "threads");
    if cols.is_empty() {
        return CheckItem {
            id: "sqlite_schema".into(),
            title: "数据库结构".into(),
            status: CompatStatus::Error,
            summary: "state_5.sqlite 缺少 threads 表或不可读".into(),
            is_drift: true,
        };
    }
    let missing: Vec<&str> = REQUIRED_THREAD_COLUMNS
        .iter()
        .copied()
        .filter(|c| !cols.contains(*c))
        .collect();
    if !missing.is_empty() {
        return CheckItem {
            id: "sqlite_schema".into(),
            title: "数据库结构".into(),
            status: CompatStatus::Error,
            summary: format!("state_5.sqlite threads 缺少关键列：{}", missing.join("、")),
            is_drift: true,
        };
    }

    let hist_db = codex_home.join("thread_history_1.sqlite");
    let hist_note = if hist_db.is_file() {
        match open_ro(&hist_db) {
            Some(hconn) => {
                let hcols = table_columns(&hconn, "thread_history_projection_state");
                if hcols.contains("next_rollout_byte_offset") {
                    "thread_history_1.sqlite 正常"
                } else {
                    return CheckItem {
                        id: "sqlite_schema".into(),
                        title: "数据库结构".into(),
                        status: CompatStatus::Warn,
                        summary:
                            "thread_history_1.sqlite 缺少 thread_history_projection_state.next_rollout_byte_offset"
                                .into(),
                        is_drift: true,
                    };
                }
            }
            None => "thread_history_1.sqlite 无法只读打开",
        }
    } else {
        "无 thread_history_1.sqlite"
    };

    CheckItem {
        id: "sqlite_schema".into(),
        title: "数据库结构".into(),
        status: CompatStatus::Ok,
        summary: format!(
            "state_5.sqlite 关键列齐全（{}/{}），{hist_note}",
            REQUIRED_THREAD_COLUMNS.len(),
            REQUIRED_THREAD_COLUMNS.len()
        ),
        is_drift: false,
    }
}

fn check_global_state(codex_home: &Path) -> CheckItem {
    let mut unknown_dbs = Vec::new();
    if let Ok(entries) = fs::read_dir(codex_home) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(".codex-global-state")
                && name.ends_with(".sqlite")
                && name != global_state::GLOBAL_STATE_SQLITE
                && !name.contains(".bak")
            {
                unknown_dbs.push(name.to_string());
            }
        }
    }
    unknown_dbs.sort();
    if !unknown_dbs.is_empty() {
        return CheckItem {
            id: "global_state".into(),
            title: "全局状态".into(),
            status: CompatStatus::Warn,
            summary: format!("检测到未知新全局状态库：{}", unknown_dbs.join("、")),
            is_drift: true,
        };
    }

    let has_sqlite = global_state::open_sqlite_readonly(codex_home).is_some();
    if !has_sqlite {
        return CheckItem {
            id: "global_state".into(),
            title: "全局状态".into(),
            status: CompatStatus::Warn,
            summary: "未找到全局状态库 .codex-global-state.sqlite".into(),
            is_drift: false,
        };
    }

    let projects = global_state::load_local_projects(codex_home)
        .map(|v| match v {
            Value::Array(a) => a.len(),
            Value::Object(o) => o.len(),
            _ => 0,
        })
        .unwrap_or(0);
    let assignments = global_state::load_thread_project_assignments(codex_home)
        .and_then(|v| v.as_object().map(|o| o.len()))
        .unwrap_or(0);
    let (wr, wr_backend) = global_state::load_writable_roots(codex_home);
    let wr_label = match wr_backend {
        WritableRootsBackend::Sqlite(keys) => format!("sqlite({}键/{}线程)", keys.len(), wr.len()),
        WritableRootsBackend::None => "无".into(),
    };
    let titles = global_state::load_sidebar_titles(codex_home).len();
    CheckItem {
        id: "global_state".into(),
        title: "全局状态".into(),
        status: CompatStatus::Ok,
        summary: format!(
            "来源=sqlite，项目={projects}，归属={assignments}，writable_roots={wr_label}，标题={titles}"
        ),
        is_drift: false,
    }
}

fn check_rollout_format(codex_home: &Path) -> CheckItem {
    let sessions = codex_home.join("sessions");
    if !sessions.is_dir() {
        return CheckItem {
            id: "rollout_format".into(),
            title: "会话分片格式".into(),
            status: CompatStatus::Warn,
            summary: "未找到 sessions 目录".into(),
            is_drift: false,
        };
    }

    let mut plain = 0usize;
    let mut zst = 0usize;
    let mut unknown_exts: BTreeSet<String> = BTreeSet::new();
    let mut visited = 0usize;
    let mut stack = vec![sessions.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_WALK_ENTRIES {
                break;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if !kind.is_symlink() {
                    stack.push(path);
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.contains(".bak") || name.ends_with(".tmp") || name.ends_with(".partial") {
                continue;
            }
            if is_compressed_shard(&path) {
                zst += 1;
            } else if is_rollout_shard(&path) {
                plain += 1;
            } else {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| format!(".{e}"))
                    .unwrap_or_else(|| "<no-ext>".into());
                unknown_exts.insert(ext);
            }
        }
    }

    let mut checked_paths = 0usize;
    let mut unresolved_paths = 0usize;
    if let (Some(conn), Ok(sessions_canon)) = (
        open_ro(&crate::codex_paths::state_db_path(codex_home)),
        sessions.canonicalize(),
    ) {
        let cols = table_columns(&conn, "threads");
        if cols.contains("rollout_path") {
            let archived_cond = if cols.contains("archived") {
                "CAST(COALESCE(archived, 0) AS INTEGER) = 0"
            } else {
                "1 = 1"
            };
            let source_cond = if cols.contains("thread_source") {
                format!("COALESCE(thread_source, '') != '{GUARDIAN_REVIEW_SOURCE}'")
            } else {
                "1 = 1".into()
            };
            let sql = format!(
                "SELECT rollout_path FROM threads WHERE {archived_cond} AND {source_cond} LIMIT {MAX_DB_PATH_CHECKS}"
            );
            if let Ok(mut stmt) = conn.prepare(&sql) {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for rp in rows.flatten() {
                        if rp.trim().is_empty() {
                            continue;
                        }
                        checked_paths += 1;
                        if crate::migration::resolve_active_shard_path(
                            &sessions_canon,
                            Path::new(&rp),
                        )
                        .is_err()
                        {
                            unresolved_paths += 1;
                        }
                    }
                }
            }
        }
    }

    if !unknown_exts.is_empty() || unresolved_paths > 0 {
        let mut reasons = Vec::new();
        if !unknown_exts.is_empty() {
            let list: Vec<_> = unknown_exts.into_iter().collect();
            reasons.push(format!("发现未知扩展名：{}", list.join("、")));
        }
        if unresolved_paths > 0 {
            reasons.push(format!(
                "索引路径无法解析：{unresolved_paths}/{checked_paths}"
            ));
        }
        return CheckItem {
            id: "rollout_format".into(),
            title: "会话分片格式".into(),
            status: CompatStatus::Warn,
            summary: format!("plain={plain}，zst={zst}；{}", reasons.join("；")),
            is_drift: true,
        };
    }

    CheckItem {
        id: "rollout_format".into(),
        title: "会话分片格式".into(),
        status: CompatStatus::Ok,
        summary: format!(
            "plain={plain}，zst={zst}，索引路径可解析={}/{}",
            checked_paths.saturating_sub(unresolved_paths),
            checked_paths
        ),
        is_drift: false,
    }
}

fn check_integration_config(codex_home: &Path) -> CheckItem {
    let config_path = codex_home.join("config.toml");
    let has_auth = codex_home.join("auth.json").is_file();
    let auth_label = if has_auth {
        "auth.json 存在"
    } else {
        "auth.json 缺失"
    };
    let Some(raw) = read_text_limited(&config_path, MAX_CONFIG_BYTES) else {
        return CheckItem {
            id: "integration_config".into(),
            title: "Codex Switch 接入配置".into(),
            status: CompatStatus::Warn,
            summary: format!("尚未找到可读的 config.toml（{auth_label}）"),
            is_drift: false,
        };
    };
    let Ok(doc) = toml::from_str::<toml::Value>(raw.trim_start_matches('\u{feff}')) else {
        return CheckItem {
            id: "integration_config".into(),
            title: "Codex Switch 接入配置".into(),
            status: CompatStatus::Warn,
            summary: format!("config.toml 解析失败（{auth_label}）"),
            is_drift: false,
        };
    };

    let provider = doc
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .unwrap_or("")
        .trim();
    let halcyon_section = doc
        .get("model_providers")
        .and_then(toml::Value::as_table)
        .and_then(|t| t.get("halcyon"));
    let Some(halcyon_table) = halcyon_section else {
        let current = if provider.is_empty() {
            "默认(未指定)"
        } else {
            provider
        };
        return CheckItem {
            id: "integration_config".into(),
            title: "Codex Switch 接入配置".into(),
            status: CompatStatus::Warn,
            summary: format!(
                "尚未在 Codex 中登记 Codex Switch 网关（当前 provider={current}，{auth_label}）"
            ),
            is_drift: false,
        };
    };

    let base_url = halcyon_table
        .get("base_url")
        .and_then(toml::Value::as_str)
        .map(|s| s.trim().trim_end_matches('/'))
        .unwrap_or("");
    if !base_url.ends_with("/v1") {
        return CheckItem {
            id: "integration_config".into(),
            title: "Codex Switch 接入配置".into(),
            status: CompatStatus::Warn,
            summary: format!(
                "Codex Switch 网关地址建议以 /v1 结尾（当前缺少 /v1），请按规范改为 http://<host:port>/v1（{auth_label}）"
            ),
            is_drift: false,
        };
    }

    if provider != "halcyon" {
        return CheckItem {
            id: "integration_config".into(),
            title: "Codex Switch 接入配置".into(),
            status: CompatStatus::Ok,
            summary: format!(
                "已登记 Codex Switch 网关（.../v1），当前使用官方/默认提供商，可在 Codex 中随时切换（{auth_label}）"
            ),
            is_drift: false,
        };
    }

    let catalog_raw = doc
        .get("model_catalog_json")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(catalog_raw) = catalog_raw else {
        return CheckItem {
            id: "integration_config".into(),
            title: "Codex Switch 接入配置".into(),
            status: if has_auth {
                CompatStatus::Ok
            } else {
                CompatStatus::Warn
            },
            summary: format!(
                "已接入 Codex Switch 网关，使用 Codex 原生拉取（未设本地目录文件，{auth_label}）"
            ),
            is_drift: false,
        };
    };

    match read_catalog_model_count(codex_home, catalog_raw) {
        Some(0) => CheckItem {
            id: "integration_config".into(),
            title: "Codex Switch 接入配置".into(),
            status: CompatStatus::Warn,
            summary: format!("已接入 Codex Switch 网关，但本地模型目录为空（{auth_label}）"),
            is_drift: false,
        },
        Some(n) => CheckItem {
            id: "integration_config".into(),
            title: "Codex Switch 接入配置".into(),
            status: if has_auth {
                CompatStatus::Ok
            } else {
                CompatStatus::Warn
            },
            summary: format!(
                "已接入 Codex Switch 网关，本地模型目录可读（{n} 个模型，{auth_label}）"
            ),
            is_drift: false,
        },
        None => CheckItem {
            id: "integration_config".into(),
            title: "Codex Switch 接入配置".into(),
            status: CompatStatus::Warn,
            summary: format!(
                "已接入 Codex Switch 网关，但本地模型目录缺失或不可读（{auth_label}）"
            ),
            is_drift: false,
        },
    }
}

fn read_catalog_model_count(codex_home: &Path, catalog_raw: &str) -> Option<usize> {
    let p = Path::new(catalog_raw);
    let path = if p.is_absolute() {
        p.to_path_buf()
    } else {
        codex_home.join(p)
    };
    let text = read_text_limited(&path, MAX_CONFIG_BYTES)?;
    let val: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    val.get("models")
        .and_then(Value::as_array)
        .map(Vec::len)
        .or_else(|| val.as_array().map(Vec::len))
}

fn check_record_schema_sample(codex_home: &Path) -> CheckItem {
    let sessions = crate::codex_paths::sessions_dir(codex_home);
    if !sessions.is_dir() {
        return CheckItem {
            id: "record_schema_sample".into(),
            title: "记录形态采样".into(),
            status: CompatStatus::Ok,
            summary: "无 sessions 目录，跳过采样".into(),
            is_drift: false,
        };
    }

    let mut shards: Vec<(Option<SystemTime>, PathBuf)> = Vec::new();
    let mut visited = 0usize;
    let mut stack = vec![sessions];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_WALK_ENTRIES {
                break;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if !kind.is_symlink() {
                    stack.push(path);
                }
            } else if kind.is_file() && is_rollout_shard(&path) {
                let modified = entry.metadata().and_then(|m| m.modified()).ok();
                shards.push((modified, path));
            }
        }
    }
    shards.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    shards.truncate(MAX_SAMPLE_SHARDS);

    if shards.is_empty() {
        return CheckItem {
            id: "record_schema_sample".into(),
            title: "记录形态采样".into(),
            status: CompatStatus::Ok,
            summary: "无活跃分片可供采样".into(),
            is_drift: false,
        };
    }

    let mut unknown_types: BTreeSet<String> = BTreeSet::new();
    let mut complex_compacted: BTreeSet<String> = BTreeSet::new();
    let mut unknown_compacted: BTreeSet<String> = BTreeSet::new();
    let mut sampled_lines = 0usize;

    for (_, path) in &shards {
        let Ok(file) = File::open(path) else {
            continue;
        };
        let stream: Box<dyn Read> = if is_compressed_shard(path) {
            let Ok(mut decoder) = zstd::stream::read::Decoder::new(file) else {
                continue;
            };
            if decoder
                .window_log_max(crate::codex_paths::ZSTD_WINDOW_LOG_MAX)
                .is_err()
            {
                continue;
            }
            Box::new(decoder.take(MAX_SAMPLE_BYTES))
        } else {
            Box::new(file.take(MAX_SAMPLE_BYTES))
        };
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        let mut shard_unknown_types: BTreeSet<String> = BTreeSet::new();
        let mut shard_complex_compacted: BTreeSet<String> = BTreeSet::new();
        let mut shard_unknown_compacted: BTreeSet<String> = BTreeSet::new();
        let mut shard_lines = 0usize;
        let mut is_guardian = false;
        for line_idx in 0..MAX_SAMPLE_LINES {
            line.clear();
            let Ok(n) = reader.read_until(b'\n', &mut line) else {
                break;
            };
            if n == 0 {
                break;
            }
            let Ok(val) = serde_json::from_slice::<Value>(&line) else {
                shard_lines += 1;
                continue;
            };
            let Some(rec_type) = val.get("type").and_then(Value::as_str) else {
                shard_lines += 1;
                continue;
            };
            if line_idx == 0
                && rec_type == "session_meta"
                && crate::model_repair::is_guardian_review_payload(&val["payload"])
            {
                is_guardian = true;
                break;
            }
            shard_lines += 1;
            if !KNOWN_RECORD_TYPES.contains(&rec_type) && rec_type.len() <= 64 {
                shard_unknown_types.insert(rec_type.to_string());
            }
            if rec_type == "compacted" {
                let payload = &val["payload"];
                if let Some(obj) = payload.as_object() {
                    let unsupported_complex =
                        crate::migration_history::is_unsupported_checkpoint_payload(payload);
                    for (k, v) in obj {
                        if v.is_null() {
                            continue;
                        }
                        if COMPLEX_COMPACTED_KEYS.contains(&k.as_str()) {
                            if unsupported_complex {
                                shard_complex_compacted.insert(k.clone());
                            }
                        } else if !KNOWN_COMPACTED_KEYS.contains(&k.as_str()) && k.len() <= 64 {
                            shard_unknown_compacted.insert(k.clone());
                        }
                    }
                }
            }
        }
        if !is_guardian {
            sampled_lines += shard_lines;
            unknown_types.extend(shard_unknown_types);
            complex_compacted.extend(shard_complex_compacted);
            unknown_compacted.extend(shard_unknown_compacted);
        }
    }

    if !unknown_types.is_empty() || !complex_compacted.is_empty() || !unknown_compacted.is_empty() {
        let is_drift = !unknown_types.is_empty() || !unknown_compacted.is_empty();
        let mut parts = Vec::new();
        if !unknown_types.is_empty() {
            parts.push(format!(
                "未知记录类型：{}",
                unknown_types.into_iter().collect::<Vec<_>>().join("、")
            ));
        }
        if !complex_compacted.is_empty() {
            parts.push(format!(
                "含未知结构复杂检查点字段：{}（离线迁移会安全拦截，不影响实时转发）",
                complex_compacted.into_iter().collect::<Vec<_>>().join("、")
            ));
        }
        if !unknown_compacted.is_empty() {
            parts.push(format!(
                "新增检查点字段：{}",
                unknown_compacted.into_iter().collect::<Vec<_>>().join("、")
            ));
        }
        return CheckItem {
            id: "record_schema_sample".into(),
            title: "记录形态采样".into(),
            status: CompatStatus::Warn,
            summary: format!(
                "采样 {} 分片 / {sampled_lines} 行；{}",
                shards.len(),
                parts.join("；")
            ),
            is_drift,
        };
    }

    CheckItem {
        id: "record_schema_sample".into(),
        title: "记录形态采样".into(),
        status: CompatStatus::Ok,
        summary: format!(
            "采样 {} 分片 / {sampled_lines} 行，未发现未知记录类型或新增检查点字段",
            shards.len()
        ),
        is_drift: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn create_state5(home: &Path, cols: &[&str], rows: &[&str]) {
        let conn = Connection::open(home.join("state_5.sqlite")).unwrap();
        let defs = cols
            .iter()
            .map(|c| {
                if *c == "archived" {
                    format!("{c} INTEGER")
                } else {
                    format!("{c} TEXT")
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        conn.execute_batch(&format!(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, {defs});"
        ))
        .unwrap();
        for sql in rows {
            conn.execute_batch(sql).unwrap();
        }
    }

    #[test]
    fn detects_sqlite_drift_and_missing_columns() {
        let dir = tempfile::tempdir().unwrap();
        Connection::open(dir.path().join("state_6.sqlite")).unwrap();
        let item = check_sqlite_schema(dir.path());
        assert_eq!(item.status, CompatStatus::Error);
        assert!(item.is_drift);
        assert!(item.summary.contains("state_6.sqlite"));

        let dir2 = tempfile::tempdir().unwrap();
        Connection::open(dir2.path().join("thread_history_2.sqlite")).unwrap();
        let item2 = check_sqlite_schema(dir2.path());
        assert_eq!(item2.status, CompatStatus::Error);
        assert!(item2.is_drift);
        assert!(item2.summary.contains("thread_history_2.sqlite"));

        let dir3 = tempfile::tempdir().unwrap();
        create_state5(dir3.path(), &["rollout_path", "model"], &[]);
        let item3 = check_sqlite_schema(dir3.path());
        assert_eq!(item3.status, CompatStatus::Error);
        assert!(item3.is_drift);
        assert!(item3.summary.contains("model_provider"));
    }

    #[test]
    fn detects_unknown_global_state_db() {
        let dir = tempfile::tempdir().unwrap();
        Connection::open(dir.path().join(".codex-global-state-v2.sqlite")).unwrap();
        let item = check_global_state(dir.path());
        assert_eq!(item.status, CompatStatus::Warn);
        assert!(item.is_drift);
        assert!(item.summary.contains(".codex-global-state-v2.sqlite"));
    }

    #[test]
    fn detects_unknown_rollout_ext_and_db_path_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        fs::write(sessions.join("rollout-demo.jsonl"), "{}\n").unwrap();
        fs::write(sessions.join("rollout-demo.bin"), "x").unwrap();
        create_state5(
            dir.path(),
            REQUIRED_THREAD_COLUMNS,
            &["INSERT INTO threads (id, rollout_path, archived, thread_source) VALUES ('t1', 'sessions/rollout-missing.jsonl', 0, 'user');"],
        );
        let item = check_rollout_format(dir.path());
        assert_eq!(item.status, CompatStatus::Warn);
        assert!(item.is_drift);
        assert!(item.summary.contains(".bin"));
        assert!(item.summary.contains("1/1"));
    }

    #[test]
    fn distinguishes_unintegrated_vs_integrated_halcyon() {
        let dir = tempfile::tempdir().unwrap();
        // 1) 未登记 [model_providers.halcyon] -> Warn (非漂移)
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = 'custom'\n[mcp_servers.demo]\nenv = { TOKEN = 'sk-never-leak-999' }\n",
        )
        .unwrap();
        let unint = check_integration_config(dir.path());
        assert_eq!(unint.status, CompatStatus::Warn);
        assert!(!unint.is_drift);
        assert!(unint
            .summary
            .contains("尚未在 Codex 中登记 Codex Switch 网关"));
        assert!(!unint.summary.contains("sk-never-leak-999"));

        // 2) 已登记但 base_url 缺 /v1 -> Warn (非漂移)
        fs::write(
            dir.path().join("config.toml"),
            "[model_providers.halcyon]\nbase_url = 'http://127.0.0.1:8788/'\n",
        )
        .unwrap();
        let missing_v1 = check_integration_config(dir.path());
        assert_eq!(missing_v1.status, CompatStatus::Warn);
        assert!(!missing_v1.is_drift);
        assert!(missing_v1.summary.contains("缺少 /v1"));

        // 3) 已登记且以 /v1 结尾，当前使用官方/默认提供商 -> Ok
        fs::write(dir.path().join("auth.json"), "{}").unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "[model_providers.halcyon]\nbase_url = 'http://127.0.0.1:8788/v1'\n",
        )
        .unwrap();
        let standby = check_integration_config(dir.path());
        assert_eq!(standby.status, CompatStatus::Ok);
        assert!(!standby.is_drift);
        assert!(standby.summary.contains("随时切换"));

        // 4) 已登记且当前活跃为 halcyon，未设本地 catalog -> Ok（原生拉取）
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = 'halcyon'\n[model_providers.halcyon]\nbase_url = 'http://127.0.0.1:8788/v1'\n",
        )
        .unwrap();
        let native = check_integration_config(dir.path());
        assert_eq!(native.status, CompatStatus::Ok);
        assert!(!native.is_drift);
        assert!(native.summary.contains("原生拉取"));

        // 5) 已登记且活跃为 halcyon，本地 catalog 可读 -> Ok；损坏/缺失 -> Warn
        fs::write(
            dir.path().join("halcyon-model-catalog.json"),
            json!({"models": [{"slug": "hcy-demo/m1"}]}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = 'halcyon'\nmodel_catalog_json = 'halcyon-model-catalog.json'\n[model_providers.halcyon]\nbase_url = 'http://127.0.0.1:8788/v1'\nexperimental_bearer_token = 'PROXY_MANAGED'\n",
        )
        .unwrap();
        let integrated = check_integration_config(dir.path());
        assert_eq!(integrated.status, CompatStatus::Ok);
        assert!(!integrated.is_drift);

        fs::write(dir.path().join("halcyon-model-catalog.json"), "{bad json").unwrap();
        let broken = check_integration_config(dir.path());
        assert_eq!(broken.status, CompatStatus::Warn);
        assert!(!broken.is_drift);
        assert!(broken.summary.contains("缺失或不可读"));
    }

    #[test]
    fn detects_unknown_record_types_and_compacted_fields_and_redacts_summary() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let fake_tid = "99999999-8888-7777-6666-555555555555";
        let fake_secret = "sk-sentinel-secret-do-not-leak";
        let fake_user = "alice-sentinel-user";
        let shard = sessions.join(format!("rollout-{fake_tid}.jsonl.zst"));
        let lines = format!(
            "{}\n{}\n{}\n",
            json!({"type": "session_meta", "payload": {"id": fake_tid, "cwd": format!("C:\\Users\\{fake_user}\\secret-proj")}}),
            json!({"type": "future_record_kind", "payload": {"text": fake_secret}}),
            json!({"type": "compacted", "payload": {"retained_context": {"unknown_nested": 1}, "brand_new_field": 1}}),
        );
        let compressed = zstd::stream::encode_all(lines.as_bytes(), 3).unwrap();
        fs::write(&shard, compressed).unwrap();
        fs::write(
            dir.path().join("config.toml"),
            format!("model_provider = 'openai'\n# {fake_secret}\n"),
        )
        .unwrap();
        fs::write(
            dir.path().join("version.json"),
            json!({"latest_version": "0.137.0"}).to_string(),
        )
        .unwrap();

        let report = run_check_with_packages(dir.path(), None, "1.2.0");
        assert_eq!(report.codex_version, "0.137.0");
        assert!(report.drift_count >= 1);
        let sample = report
            .items
            .iter()
            .find(|i| i.id == "record_schema_sample")
            .unwrap();
        assert_eq!(sample.status, CompatStatus::Warn);
        assert!(sample.is_drift);
        assert!(sample.summary.contains("future_record_kind"));
        assert!(sample.summary.contains("retained_context"));
        assert!(sample.summary.contains("brand_new_field"));

        let summary = &report.redacted_summary;
        assert!(!summary.contains(fake_tid));
        assert!(!summary.contains(fake_secret));
        assert!(!summary.contains(fake_user));
        assert!(!summary.contains(&dir.path().to_string_lossy().to_string()));
        assert!(!summary.contains("secret-proj"));
    }

    #[test]
    fn detects_version_from_packages_first_then_version_json() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkgs");
        fs::create_dir_all(pkg.join("OpenAI.CodexPrimaryRuntime.vbad-dir")).unwrap();
        fs::create_dir_all(pkg.join("OpenAI.CodexPrimaryRuntime.v26-1215-218-0_abc123def"))
            .unwrap();
        fs::create_dir_all(pkg.join("OpenAI.CodexPrimaryRuntime.v26-1221-1159-0_xyz789ghi"))
            .unwrap();
        fs::create_dir_all(pkg.join("OpenAI.Codex_abc123def")).unwrap();
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::write(
            home.join("version.json"),
            json!({"latest_version": "0.137.0"}).to_string(),
        )
        .unwrap();

        assert_eq!(detect_codex_version_in(&home, Some(&pkg)), "26.1221.1159.0");
        assert_eq!(detect_codex_version_in(&home, None), "0.137.0");
    }

    #[test]
    fn distinguishes_known_metadata_complex_fields_and_true_drift() {
        // 1) 仅含 window_number / compaction_response_id -> Ok & drift_count == 0
        let d1 = tempfile::tempdir().unwrap();
        let s1 = d1.path().join("sessions");
        fs::create_dir(&s1).unwrap();
        fs::write(
            s1.join("rollout-meta.jsonl"),
            format!(
                "{}\n",
                json!({"type": "compacted", "payload": {"window_number": 3, "compaction_response_id": "resp-1"}})
            ),
        )
        .unwrap();
        let r1 = run_check_with_packages(d1.path(), None, "1.2.0");
        assert_eq!(r1.drift_count, 0);
        let i1 = r1
            .items
            .iter()
            .find(|i| i.id == "record_schema_sample")
            .unwrap();
        assert_eq!(i1.status, CompatStatus::Ok);
        assert!(!i1.is_drift);

        // 2) 已知合法结构的复杂字段 -> Ok & drift_count == 0
        let d2 = tempfile::tempdir().unwrap();
        let s2 = d2.path().join("sessions");
        fs::create_dir(&s2).unwrap();
        fs::write(
            s2.join("rollout-complex-ok.jsonl"),
            format!(
                "{}\n",
                json!({"type": "compacted", "payload": {"retained_context": {}, "guardian_history": [], "resume_metadata": {}}})
            ),
        )
        .unwrap();
        let r2 = run_check_with_packages(d2.path(), None, "1.2.0");
        assert_eq!(r2.drift_count, 0);
        let i2 = r2
            .items
            .iter()
            .find(|i| i.id == "record_schema_sample")
            .unwrap();
        assert_eq!(i2.status, CompatStatus::Ok);
        assert!(!i2.is_drift);

        // 3) 含未知结构的复杂字段 -> Warn, is_drift == false, drift_count == 0
        let d2b = tempfile::tempdir().unwrap();
        let s2b = d2b.path().join("sessions");
        fs::create_dir(&s2b).unwrap();
        fs::write(
            s2b.join("rollout-complex-bad.jsonl"),
            format!(
                "{}\n",
                json!({"type": "compacted", "payload": {"retained_context": {"unknown_nested": 1}}})
            ),
        )
        .unwrap();
        let r2b = run_check_with_packages(d2b.path(), None, "1.2.0");
        assert_eq!(r2b.drift_count, 0);
        let i2b = r2b
            .items
            .iter()
            .find(|i| i.id == "record_schema_sample")
            .unwrap();
        assert_eq!(i2b.status, CompatStatus::Warn);
        assert!(!i2b.is_drift);
        assert!(i2b.summary.contains("未知结构复杂检查点字段"));
        assert!(i2b.summary.contains("不影响实时转发"));

        // 4) 出现真正未知新字段 -> Warn, is_drift == true, drift_count >= 1
        let d3 = tempfile::tempdir().unwrap();
        let s3 = d3.path().join("sessions");
        fs::create_dir(&s3).unwrap();
        fs::write(
            s3.join("rollout-drift.jsonl"),
            format!(
                "{}\n",
                json!({"type": "compacted", "payload": {"brand_new_field": true}})
            ),
        )
        .unwrap();
        let r3 = run_check_with_packages(d3.path(), None, "1.2.0");
        assert!(r3.drift_count >= 1);
        let i3 = r3
            .items
            .iter()
            .find(|i| i.id == "record_schema_sample")
            .unwrap();
        assert_eq!(i3.status, CompatStatus::Warn);
        assert!(i3.is_drift);
        assert!(i3.summary.contains("brand_new_field"));
    }

    #[test]
    fn skips_guardian_review_shards_during_schema_sample() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = crate::codex_paths::sessions_dir(dir.path());
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            sessions.join("rollout-guardian.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"type": "session_meta", "payload": {"id": "g1", "source": {"subagent": {"other": "guardian"}}}}),
                json!({"type": "guardian_internal_only_type", "payload": {}}),
            ),
        )
        .unwrap();
        let report = run_check_with_packages(dir.path(), None, "1.2.0");
        assert_eq!(report.drift_count, 0);
        let sample = report
            .items
            .iter()
            .find(|i| i.id == "record_schema_sample")
            .unwrap();
        assert_eq!(sample.status, CompatStatus::Ok);
        assert!(!sample.is_drift);
    }
}
