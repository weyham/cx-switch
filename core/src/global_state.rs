//! Codex 全局状态读取助手（仅读取 `.codex-global-state.sqlite`）。
//!
//! 桌面端将全局状态存入 `.codex-global-state.sqlite` 的
//! `settings(scope, key, value)` 表。本模块统一提供只读读取与写回后端判定；
//! SQLite 缺失时优雅返回空集合 / `WritableRootsBackend::None`。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

pub const GLOBAL_STATE_SQLITE: &str = ".codex-global-state.sqlite";
const WRITABLE_ROOTS_KEY: &str = "thread-writable-roots";
const WRITABLE_ROOTS_OWNER_PREFIX: &str = "electron-owner-value:thread-writable-roots:";
const DESCRIPTIONS_KEY: &str = "thread-descriptions-v1";

/// `thread-writable-roots` 的实际数据来源，供修复侧选择安全的写回策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WritableRootsBackend {
    /// 来自 `.codex-global-state.sqlite` 的 `(scope, key)` 行列表。
    Sqlite(Vec<(String, String)>),
    /// 未找到有效记录（或 SQLite 缺失）。
    None,
}

/// 读取 `.codex-global-state.sqlite` 的路径（不判断存在性）。
pub fn sqlite_path(codex_home: &Path) -> PathBuf {
    codex_home.join(GLOBAL_STATE_SQLITE)
}

/// 以只读方式打开 `.codex-global-state.sqlite`，并确认 `settings` 表存在。
pub fn open_sqlite_readonly(codex_home: &Path) -> Option<Connection> {
    let path = sqlite_path(codex_home);
    if !path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let has_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'settings' LIMIT 1",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    has_table.then_some(conn)
}

fn read_sqlite_global_json(conn: &Connection, key: &str) -> Option<Value> {
    let raw: String = conn
        .query_row(
            "SELECT value FROM settings WHERE scope = 'global' AND key = ?1 LIMIT 1",
            [key],
            |row| row.get(0),
        )
        .ok()?;
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()
}

/// 读取 `local-projects`（仅 SQLite `scope='global'`）。
pub fn load_local_projects(codex_home: &Path) -> Option<Value> {
    let conn = open_sqlite_readonly(codex_home)?;
    read_sqlite_global_json(&conn, "local-projects")
}

/// 读取 `thread-project-assignments`（仅 SQLite `scope='global'`）。
pub fn load_thread_project_assignments(codex_home: &Path) -> Option<Value> {
    let conn = open_sqlite_readonly(codex_home)?;
    read_sqlite_global_json(&conn, "thread-project-assignments")
}

fn project_values(local: &Value) -> Vec<&Value> {
    match local {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) => map.values().collect(),
        _ => Vec::new(),
    }
}

/// 有项目归属的 thread id 集合（`thread-project-assignments` → `local-projects`）。
pub fn load_project_thread_ids(codex_home: &Path) -> HashSet<String> {
    let mut ids = HashSet::new();
    let (Some(local), Some(assign_val)) = (
        load_local_projects(codex_home),
        load_thread_project_assignments(codex_home),
    ) else {
        return ids;
    };
    let projects: HashSet<String> = project_values(&local)
        .into_iter()
        .filter_map(|p| p.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    if let Some(assign) = assign_val.as_object() {
        for (thread_id, value) in assign {
            if let Some(project_id) = value.get("projectId").and_then(Value::as_str) {
                if projects.contains(project_id) {
                    ids.insert(thread_id.clone());
                }
            }
        }
    }
    ids
}

/// 项目归属展示名：`thread_id` → 项目名。
pub fn load_project_names(codex_home: &Path) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let (Some(local), Some(assign_val)) = (
        load_local_projects(codex_home),
        load_thread_project_assignments(codex_home),
    ) else {
        return names;
    };
    let mut id_to_name = HashMap::new();
    for project in project_values(&local) {
        let id = project.get("id").and_then(Value::as_str);
        let name = project
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|n| !n.is_empty());
        if let (Some(id), Some(name)) = (id, name) {
            id_to_name.insert(id.to_string(), name.to_string());
        }
    }
    if let Some(assign) = assign_val.as_object() {
        for (thread_id, value) in assign {
            if let Some(name) = value
                .get("projectId")
                .and_then(Value::as_str)
                .and_then(|pid| id_to_name.get(pid))
            {
                names.insert(thread_id.clone(), name.clone());
            }
        }
    }
    names
}

/// `thread_id` → 项目当前可用的 `rootPaths`（仅当项目归属存在且全部路径均存在）。
pub fn load_project_roots(codex_home: &Path) -> HashMap<String, Vec<String>> {
    let mut map = HashMap::new();
    let (Some(local), Some(assign_val)) = (
        load_local_projects(codex_home),
        load_thread_project_assignments(codex_home),
    ) else {
        return map;
    };
    let mut projects = HashMap::new();
    for project in project_values(&local) {
        let Some(id) = project.get("id").and_then(Value::as_str) else {
            continue;
        };
        let roots: Vec<String> = project
            .get("rootPaths")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !roots.is_empty() && roots.iter().all(|r| Path::new(r).is_dir()) {
            projects.insert(id.to_string(), roots);
        }
    }
    if let Some(assignments) = assign_val.as_object() {
        for (thread_id, assignment) in assignments {
            if let Some(pid) = assignment.get("projectId").and_then(Value::as_str) {
                if let Some(roots) = projects.get(pid) {
                    map.insert(thread_id.clone(), roots.clone());
                }
            }
        }
    }
    map
}

/// 读取侧边栏任务描述/标题（`thread_id` → 标题）。
///
/// 仅从 `.codex-global-state.sqlite` 读取所有 `thread-descriptions-v1` 行
/// （非 `signed-out` 作用域优先于 `signed-out`）以及 `global/electron-persisted-atom-state`。
pub fn load_sidebar_titles(codex_home: &Path) -> HashMap<String, String> {
    let mut titles = HashMap::new();
    let Some(conn) = open_sqlite_readonly(codex_home) else {
        return titles;
    };
    let mut signed_out_rows = Vec::new();
    let mut owner_rows = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT scope, value FROM settings WHERE key = ?1 ORDER BY scope")
    {
        if let Ok(rows) = stmt.query_map([DESCRIPTIONS_KEY], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            for (scope, raw) in rows.flatten() {
                if let Ok(val) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) {
                    if scope.ends_with(":signed-out") {
                        signed_out_rows.push(val);
                    } else {
                        owner_rows.push(val);
                    }
                }
            }
        }
    }
    for val in owner_rows.into_iter().chain(signed_out_rows) {
        insert_description_entries(&val, &mut titles);
    }
    if let Some(atom) = read_sqlite_global_json(&conn, "electron-persisted-atom-state") {
        if let Some(desc) = atom.get(DESCRIPTIONS_KEY) {
            insert_description_entries(desc, &mut titles);
        }
    }
    titles
}

fn insert_description_entries(value: &Value, out: &mut HashMap<String, String>) {
    let Some(map) = value.as_object() else {
        return;
    };
    for (thread_id, v) in map {
        if let Some(title) = v.as_str().map(str::trim).filter(|t| !t.is_empty()) {
            out.entry(thread_id.clone())
                .or_insert_with(|| title.to_string());
        }
    }
}

/// 判断 SQLite `(scope, key)` 是否属于受支持且可安全写回的 `writable-roots` 行。
pub(crate) fn is_supported_writable_roots_key(scope: &str, key: &str) -> bool {
    scope == "global" && (key == WRITABLE_ROOTS_KEY || key.starts_with(WRITABLE_ROOTS_OWNER_PREFIX))
}

/// 读取 `thread-writable-roots`（仅 SQLite `scope='global'`，兼容多 owner 键）。
pub fn load_writable_roots(
    codex_home: &Path,
) -> (HashMap<String, Vec<String>>, WritableRootsBackend) {
    let Some(conn) = open_sqlite_readonly(codex_home) else {
        return (HashMap::new(), WritableRootsBackend::None);
    };
    let mut merged: HashMap<String, Vec<String>> = HashMap::new();
    let mut backend_keys: Vec<(String, String)> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT scope, key, value FROM settings
         WHERE scope = 'global' AND (key = ?1 OR key LIKE ?2)
         ORDER BY scope, key",
    ) {
        let like_pattern = format!("{WRITABLE_ROOTS_OWNER_PREFIX}%");
        if let Ok(rows) = stmt.query_map([WRITABLE_ROOTS_KEY, &like_pattern], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (scope, key, raw) in rows.flatten() {
                if !is_supported_writable_roots_key(&scope, &key) {
                    continue;
                }
                let Ok(Value::Object(obj)) =
                    serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
                else {
                    continue;
                };
                backend_keys.push((scope, key));
                for (tid, roots_val) in obj {
                    let Some(arr) = roots_val.as_array() else {
                        continue;
                    };
                    let entry = merged.entry(tid).or_default();
                    for item in arr.iter().filter_map(Value::as_str) {
                        if !entry.iter().any(|existing| existing == item) {
                            entry.push(item.to_string());
                        }
                    }
                }
            }
        }
    }
    if !backend_keys.is_empty() {
        return (merged, WritableRootsBackend::Sqlite(backend_keys));
    }
    (HashMap::new(), WritableRootsBackend::None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn create_sqlite(home: &Path, rows: &[(&str, &str, Value)]) {
        let conn = Connection::open(sqlite_path(home)).unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (
                scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
                PRIMARY KEY (scope, key)
            ) WITHOUT ROWID;",
        )
        .unwrap();
        for (scope, key, val) in rows {
            conn.execute(
                "INSERT INTO settings (scope, key, value) VALUES (?1, ?2, ?3)",
                rusqlite::params![scope, key, val.to_string()],
            )
            .unwrap();
        }
    }

    #[test]
    fn missing_sqlite_returns_empty_and_ignores_legacy_json() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj-a");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            dir.path().join(".codex-global-state.json"),
            json!({
                "local-projects": [{"id": "p1", "name": "Alpha", "rootPaths": [root]}],
                "thread-project-assignments": {"t1": {"projectId": "p1"}},
                "thread-writable-roots": {"t1": [root]},
                "electron-persisted-atom-state": {"thread-descriptions-v1": {"t1": "旧JSON标题"}}
            })
            .to_string(),
        )
        .unwrap();

        assert!(load_project_thread_ids(dir.path()).is_empty());
        assert!(load_project_names(dir.path()).is_empty());
        assert!(load_project_roots(dir.path()).is_empty());
        assert!(load_sidebar_titles(dir.path()).is_empty());
        let (wr, backend) = load_writable_roots(dir.path());
        assert_eq!(backend, WritableRootsBackend::None);
        assert!(wr.is_empty());
    }

    #[test]
    fn sqlite_only_reads_projects_multi_owner_roots_and_titles() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj-b");
        std::fs::create_dir(&root).unwrap();
        create_sqlite(
            dir.path(),
            &[
                (
                    "global",
                    "local-projects",
                    json!({"p1": {"id": "p1", "name": "Beta", "rootPaths": [root]}}),
                ),
                (
                    "global",
                    "thread-project-assignments",
                    json!({"t1": {"projectId": "p1"}, "t2": {"projectId": "missing"}}),
                ),
                ("global", "thread-writable-roots", json!({"t1": ["path-a"]})),
                (
                    "global",
                    "electron-owner-value:thread-writable-roots:owner-1",
                    json!({"t1": ["path-a", "path-b"], "t3": ["path-c"]}),
                ),
                (
                    "global",
                    "electron-owner-value:thread-writable-roots:owner-2",
                    json!({"t3": ["path-d"]}),
                ),
                (
                    "non-global-scope",
                    "thread-writable-roots",
                    json!({"t-ignored": ["path-ignored"]}),
                ),
                (
                    "electron-owner-atoms:signed-out",
                    "thread-descriptions-v1",
                    json!({"t1": "匿名标题", "t2": "仅匿名"}),
                ),
                (
                    "electron-owner-atoms:owner-1",
                    "thread-descriptions-v1",
                    json!({"t1": "账号标题"}),
                ),
            ],
        );

        let ids = load_project_thread_ids(dir.path());
        assert!(ids.contains("t1"));
        assert!(!ids.contains("t2"));
        assert_eq!(
            load_project_names(dir.path()).get("t1").map(String::as_str),
            Some("Beta")
        );
        let (wr, backend) = load_writable_roots(dir.path());
        assert!(matches!(backend, WritableRootsBackend::Sqlite(ref k) if k.len() == 3));
        assert!(!wr.contains_key("t-ignored"));
        assert_eq!(
            wr.get("t1").unwrap(),
            &vec!["path-a".to_string(), "path-b".to_string()]
        );
        assert_eq!(
            wr.get("t3").unwrap(),
            &vec!["path-c".to_string(), "path-d".to_string()]
        );
        let titles = load_sidebar_titles(dir.path());
        assert_eq!(titles.get("t1").map(String::as_str), Some("账号标题"));
        assert_eq!(titles.get("t2").map(String::as_str), Some("仅匿名"));
    }
}
