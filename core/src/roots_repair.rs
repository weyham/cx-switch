//! 会话工作目录（writable roots）失效扫描与修复。
//!
//! 数据源：`.codex-global-state.sqlite` 的 `settings` 表（兼容 `global` 与
//! `electron-owner-value:thread-writable-roots:<owner>`）。
//! Codex 运行期间会用内存态覆写全局状态，因此**修复只在 Codex 未运行时执行**。
//!
//! 分类规则：
//! - 线程有项目归属（thread-project-assignments → local-projects）且项目
//!   当前 rootPaths 存在 → 失效根**重定向**到项目 rootPaths；
//! - 无归属的 scratch 根（visualizations 等）→ 默认**移除**。

use std::path::{Path, PathBuf};

use rusqlite::{backup::Backup, Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::global_state::{
    self, is_supported_writable_roots_key, load_project_roots, load_writable_roots,
    WritableRootsBackend,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RootAction {
    /// 重定向到项目当前 rootPaths。
    Remap(Vec<String>),
    /// 移除该失效根（scratch 默认动作）。
    Remove,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StaleRoot {
    pub path: String,
    pub action: RootAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StaleRootsReport {
    pub thread_id: String,
    pub stale: Vec<StaleRoot>,
}

/// 扫描全部线程的失效 writable roots（仅 `.codex-global-state.sqlite`）。
pub fn scan_stale_roots(codex_home: &Path) -> Vec<StaleRootsReport> {
    let (wr, backend) = load_writable_roots(codex_home);
    if matches!(backend, WritableRootsBackend::None) || wr.is_empty() {
        return Vec::new();
    }
    let project_roots = load_project_roots(codex_home);
    let mut reports = Vec::new();
    for (thread_id, roots) in wr {
        let mut stale = Vec::new();
        for root in roots {
            if Path::new(&root).is_dir() {
                continue;
            }
            let action = match project_roots.get(&thread_id) {
                Some(targets) => RootAction::Remap(targets.clone()),
                None => RootAction::Remove,
            };
            stale.push(StaleRoot { path: root, action });
        }
        if !stale.is_empty() {
            reports.push(StaleRootsReport { thread_id, stale });
        }
    }
    reports.sort_by(|a, b| a.thread_id.cmp(&b.thread_id));
    reports
}

/// 对指定线程应用修复。返回 (改动线程数, 备份路径)。
///
/// 调用方必须保证 Codex 未运行（其内存态会覆写全局状态）。
pub fn repair_stale_roots(
    codex_home: &Path,
    thread_ids: &[String],
) -> Result<(usize, PathBuf), String> {
    if thread_ids.is_empty() {
        return Ok((0, PathBuf::new()));
    }
    let (_, backend) = load_writable_roots(codex_home);
    match backend {
        WritableRootsBackend::Sqlite(keys) => {
            repair_stale_roots_sqlite(codex_home, thread_ids, &keys)
        }
        WritableRootsBackend::None => Ok((0, PathBuf::new())),
    }
}

fn repair_stale_roots_sqlite(
    codex_home: &Path,
    thread_ids: &[String],
    keys: &[(String, String)],
) -> Result<(usize, PathBuf), String> {
    let db_path = global_state::sqlite_path(codex_home);
    let project_roots = load_project_roots(codex_home);
    let mut conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| format!("打开全局状态库失败: {e}"))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| format!("设置全局状态库超时失败: {e}"))?;

    // 先在只读阶段验证待改写行的结构是否明确且受支持；有任何歧义均 fail closed 不盲写。
    let mut updates: Vec<(String, String, String, usize)> = Vec::new();
    let mut changed_threads = std::collections::HashSet::new();
    for (scope, key) in keys {
        let raw: String = match conn.query_row(
            "SELECT value FROM settings WHERE scope = ?1 AND key = ?2",
            rusqlite::params![scope, key],
            |r| r.get(0),
        ) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let mut obj: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .map_err(|_| format!("全局状态库键 {scope}/{key} 不是合法 JSON，仅做只读诊断"))?;
        let Some(map) = obj.as_object_mut() else {
            return Err(format!(
                "全局状态库键 {scope}/{key} 结构非对象，仅做只读诊断"
            ));
        };
        let has_target = thread_ids.iter().any(|tid| map.contains_key(tid));
        if !has_target {
            continue;
        }
        if !is_supported_writable_roots_key(scope, key) {
            return Err(format!(
                "全局状态库键 {scope}/{key} 形态不在可安全写回范围内，仅做只读诊断"
            ));
        }
        let mut row_changed = 0usize;
        for tid in thread_ids {
            let Some(val) = map.get_mut(tid) else {
                continue;
            };
            let Some(arr) = val.as_array() else {
                return Err(format!(
                    "全局状态库键 {scope}/{key} 的条目非数组，仅做只读诊断"
                ));
            };
            if !arr.iter().all(Value::is_string) {
                return Err(format!(
                    "全局状态库键 {scope}/{key} 含非字符串目录项，仅做只读诊断"
                ));
            }
            let (next, touched) = rewrite_roots_array(arr, project_roots.get(tid));
            if touched {
                *val = Value::Array(next);
                changed_threads.insert(tid.clone());
                row_changed += 1;
            }
        }
        if row_changed > 0 {
            let serialized = serde_json::to_string(&obj).map_err(|e| e.to_string())?;
            updates.push((scope.clone(), key.clone(), serialized, row_changed));
        }
    }

    if updates.is_empty() {
        return Ok((0, PathBuf::new()));
    }

    let stamp = jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::system())
        .strftime("%Y%m%d-%H%M%S")
        .to_string();
    let backup = db_path.with_file_name(format!(
        "{}.bak-halcyon-{stamp}-{}",
        global_state::GLOBAL_STATE_SQLITE,
        uuid::Uuid::new_v4()
    ));
    {
        let mut dst =
            Connection::open(&backup).map_err(|e| format!("创建全局状态库备份失败: {e}"))?;
        let res = Backup::new(&conn, &mut dst)
            .and_then(|b| b.run_to_completion(256, std::time::Duration::from_millis(10), None))
            .and_then(|()| {
                dst.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get::<_, String>(0))
                    .map(|_| ())
            });
        if let Err(e) = res {
            drop(dst);
            let _ = std::fs::remove_file(&backup);
            return Err(format!("全局状态库一致性快照备份失败: {e}"));
        }
    }

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| format!("开启全局状态库事务失败: {e}"))?;
    for (scope, key, value, _) in &updates {
        tx.execute(
            "UPDATE settings SET value = ?1 WHERE scope = ?2 AND key = ?3",
            rusqlite::params![value, scope, key],
        )
        .map_err(|e| format!("更新全局状态库失败: {e}"))?;
    }
    tx.commit()
        .map_err(|e| format!("提交全局状态库事务失败: {e}"))?;
    Ok((changed_threads.len(), backup))
}

fn rewrite_roots_array(roots: &[Value], remap_targets: Option<&Vec<String>>) -> (Vec<Value>, bool) {
    let mut next: Vec<Value> = Vec::new();
    let mut remapped = false;
    let mut touched = false;
    for root in roots.iter().filter_map(Value::as_str) {
        if Path::new(root).is_dir() {
            push_unique(&mut next, root);
            continue;
        }
        touched = true;
        if !remapped {
            if let Some(targets) = remap_targets {
                for target in targets {
                    push_unique(&mut next, target);
                }
                remapped = true;
            }
        }
        // 无项目归属的失效根：移除（默认动作）
    }
    (next, touched)
}

fn push_unique(list: &mut Vec<Value>, value: &str) {
    if !list.iter().any(|v| v.as_str() == Some(value)) {
        list.push(Value::String(value.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repairs_sqlite_owner_writable_roots_with_backup_and_rejects_ambiguous_shape() {
        let dir = tempfile::tempdir().unwrap();
        let valid_root = dir.path().join("valid-proj");
        std::fs::create_dir(&valid_root).unwrap();
        let missing_root = dir.path().join("gone-proj");
        let db_path = global_state::sqlite_path(dir.path());
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (
                scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
                PRIMARY KEY (scope, key)
            ) WITHOUT ROWID;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings VALUES ('global', 'local-projects', ?1)",
            [json!({"p1": {"id": "p1", "name": "Demo", "rootPaths": [valid_root]}}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings VALUES ('global', 'thread-project-assignments', ?1)",
            [json!({"t1": {"projectId": "p1"}}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings VALUES ('global', 'electron-owner-value:thread-writable-roots:owner-1', ?1)",
            [json!({"t1": [missing_root], "t2": [missing_root]}).to_string()],
        )
        .unwrap();
        drop(conn);

        let reports = scan_stale_roots(dir.path());
        assert_eq!(reports.len(), 2);
        assert!(matches!(reports[0].stale[0].action, RootAction::Remap(_)));
        assert_eq!(reports[1].stale[0].action, RootAction::Remove);

        let (changed, backup) =
            repair_stale_roots(dir.path(), &["t1".into(), "t2".into()]).unwrap();
        assert_eq!(changed, 2);
        assert!(backup.is_file());
        assert!(scan_stale_roots(dir.path()).is_empty());

        // 非 global scope 的 thread-writable-roots 不应被扫描出来，也不得盲写 sqlite。
        let conn2 = Connection::open(&db_path).unwrap();
        conn2
            .execute(
                "INSERT INTO settings VALUES ('unknown-scope', 'thread-writable-roots', ?1)",
                [json!({"t3": [missing_root]}).to_string()],
            )
            .unwrap();
        conn2
            .execute(
                "INSERT INTO settings VALUES ('global', 'thread-writable-roots', ?1)",
                [json!({"t4": "not-an-array"}).to_string()],
            )
            .unwrap();
        drop(conn2);
        assert!(scan_stale_roots(dir.path()).is_empty());
        let (ignored_changed, _) = repair_stale_roots(dir.path(), &["t3".into()]).unwrap();
        assert_eq!(ignored_changed, 0);

        // global scope 下形态歧义仍必须 fail closed，不盲写 sqlite。
        let err = repair_stale_roots(dir.path(), &["t4".into()]).unwrap_err();
        assert!(err.contains("只读诊断"), "unexpected err: {err}");
    }
}
