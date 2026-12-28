//! 任务删除安全：官方删除标记（tombstone）与队列待执行项联动测试。
//! 全部使用合成 UUID 与临时目录，不触碰真实用户任务。

use std::fs;
use std::path::Path;

use halcyon_core::appserver::{self, AppServerClient, BatchItemOutcome, BatchItemStatus};
use halcyon_core::auto_repair::{AutoRepair, QueueItem, QueueStatus, RepairKinds};
use halcyon_core::task_center::{
    get_task_detail_with_data_dir, list_tasks_with_data_dir, record_successful_deletes, TaskFilter,
};
use rusqlite::Connection;
use serde_json::json;

const TOMBSTONE_FILE: &str = "deleted-task-tombstones.json";
const QUEUE_FILE: &str = "auto-repair-queue.json";
const HISTORY_FILE: &str = "repair-history.jsonl";
const SECRET_MARKER: &str = "SYNTHETIC-SECRET-BODY-MARKER-9f2c";

fn outcome(tid: &str, status: BatchItemStatus) -> BatchItemOutcome {
    BatchItemOutcome {
        thread_id: tid.to_string(),
        status,
        error: if status == BatchItemStatus::Failed {
            Some("synthetic failure".to_string())
        } else {
            None
        },
        backup_path: None,
    }
}

fn mk_item(tid: &str, status: QueueStatus, requires_validation: bool) -> QueueItem {
    QueueItem {
        thread_id: tid.to_string(),
        title: Some(format!("title for {tid}")),
        project: Some("synthetic-project".to_string()),
        status,
        migration_from: None,
        target_provider: None,
        target_model: None,
        target_cwd: None,
        requires_validation,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds::model_only(),
    }
}

fn write_rollout(path: &Path, tid: &str, cwd: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let text = format!(
        "{}\n{}\n",
        json!({
            "timestamp": "2026-01-01T00:00:00Z", "ordinal": 0, "type": "session_meta",
            "payload": { "id": tid, "cwd": cwd.to_string_lossy(), "thread_source": "user" }
        }),
        json!({
            "timestamp": "2026-01-01T00:00:01Z", "ordinal": 1, "type": "response_item",
            "payload": { "type": "message", "role": "user",
                "content": [{ "type": "input_text", "text": SECRET_MARKER }] }
        })
    );
    if path.extension().is_some_and(|e| e == "zst") {
        fs::write(path, zstd::stream::encode_all(text.as_bytes(), 1).unwrap()).unwrap();
    } else {
        fs::write(path, text).unwrap();
    }
}

fn create_simple_index(home: &Path) {
    let conn = Connection::open(home.join("state_5.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT);
         INSERT INTO projects VALUES ('p1', 'proj');
         CREATE TABLE threads (
             id TEXT PRIMARY KEY, title TEXT, name TEXT, project_id TEXT, cwd TEXT,
             model_provider TEXT, model TEXT, reasoning_effort TEXT, thread_source TEXT,
             archived INTEGER, created_at INTEGER, updated_at INTEGER, rollout_path TEXT
         );",
    )
    .unwrap();
}

fn insert_simple_thread(conn: &Connection, tid: &str, rollout: &Path, cwd: &Path) {
    conn.execute(
        "INSERT INTO threads VALUES (?1, 't', NULL, 'p1', ?2, 'openai', 'gpt-5', 'medium',
            'user', 0, 1, 2, ?3)",
        rusqlite::params![
            tid,
            cwd.to_string_lossy(),
            rollout.to_string_lossy().replace('\\', "/")
        ],
    )
    .unwrap();
}

fn list_ids(home: &Path, data_dir: &Path) -> Vec<String> {
    list_tasks_with_data_dir(home, data_dir, None, &TaskFilter::default())
        .into_iter()
        .map(|t| t.thread_id)
        .collect()
}

fn assert_no_leak(text: &str, forbidden: &[&str]) {
    for needle in forbidden {
        assert!(!text.contains(needle), "输出泄漏了禁用内容片段");
    }
}

#[test]
fn tombstone_filters_only_deleted_orphans_and_allows_uuid_reuse() {
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path().join("codex-home");
    let data_dir = tmp.path().join("cxs-data");
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(home.join("sessions")).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    create_simple_index(&home);

    let t_db = uuid::Uuid::new_v4().to_string();
    let t_done = uuid::Uuid::new_v4().to_string();
    let t_orphan = uuid::Uuid::new_v4().to_string();
    let t_fail = uuid::Uuid::new_v4().to_string();
    let t_abort = uuid::Uuid::new_v4().to_string();

    let db_roll = home.join(format!("sessions/rollout-2026-01-01T00-00-00-{t_db}.jsonl"));
    write_rollout(&db_roll, &t_db, &cwd);
    insert_simple_thread(
        &Connection::open(home.join("state_5.sqlite")).unwrap(),
        &t_db,
        &db_roll,
        &cwd,
    );

    // t_done 在 state_5 已无行但残留普通与压缩孤立分片；其余为本来就未入索引或失败/中止的孤立分片。
    write_rollout(
        &home.join(format!(
            "sessions/rollout-2026-01-01T00-00-00-{t_done}.jsonl"
        )),
        &t_done,
        &cwd,
    );
    write_rollout(
        &home.join(format!(
            "sessions/rollout-2026-01-02T00-00-00-{t_done}_part.jsonl.zst"
        )),
        &t_done,
        &cwd,
    );
    for tid in [&t_orphan, &t_fail, &t_abort] {
        write_rollout(
            &home.join(format!("sessions/rollout-2026-01-01T00-00-00-{tid}.jsonl")),
            tid,
            &cwd,
        );
    }

    // 未写标记前，孤立兜底会把 t_done 重新列出（复现“删除后复活”）。
    let before = list_ids(&home, &data_dir);
    assert!(before.contains(&t_done) && before.contains(&t_orphan));

    let outcomes = [
        outcome(&t_done, BatchItemStatus::Done),
        outcome(&t_fail, BatchItemStatus::Failed),
        outcome(&t_abort, BatchItemStatus::Aborted),
    ];
    assert_eq!(record_successful_deletes(&data_dir, &outcomes).unwrap(), 1);

    let after = list_ids(&home, &data_dir);
    for keep in [&t_db, &t_orphan, &t_fail, &t_abort] {
        assert!(after.contains(keep), "未删除/未命中的任务不应被误过滤");
    }
    assert!(
        !after.contains(&t_done),
        "成功删除任务的残留孤立分片不得复活"
    );
    assert!(get_task_detail_with_data_dir(&home, &data_dir, None, &t_done).is_err());
    assert!(get_task_detail_with_data_dir(&home, &data_dir, None, &t_orphan).is_ok());
    assert!(get_task_detail_with_data_dir(&home, &data_dir, None, &t_fail).is_ok());

    // 标记文件只含 UUID，不含路径、标题或对话正文，不含失败/中止 tid。
    let tomb_path = data_dir.join(TOMBSTONE_FILE);
    let raw = fs::read_to_string(&tomb_path).unwrap();
    let parsed: Vec<String> = serde_json::from_str(&raw).unwrap();
    assert_eq!(parsed, vec![t_done.clone()]);
    let tmp_str = tmp.path().to_string_lossy().into_owned();
    assert_no_leak(
        &raw,
        &[
            &tmp_str,
            &t_orphan,
            &t_fail,
            &t_abort,
            SECRET_MARKER,
            "title for",
        ],
    );

    // 重复记录与重复列表幂等。
    let raw_bytes = fs::read(&tomb_path).unwrap();
    assert_eq!(record_successful_deletes(&data_dir, &outcomes).unwrap(), 0);
    assert_eq!(fs::read(&tomb_path).unwrap(), raw_bytes);
    assert_eq!(list_ids(&home, &data_dir), list_ids(&home, &data_dir));

    // UUID 重用：重新写入 state_5 后按新任务正常展示，不再被孤立标记压制。
    let reuse_roll = home.join(format!(
        "sessions/rollout-2026-03-01T00-00-00-{t_done}_new.jsonl"
    ));
    write_rollout(&reuse_roll, &t_done, &cwd);
    {
        let conn = Connection::open(home.join("state_5.sqlite")).unwrap();
        insert_simple_thread(&conn, &t_done, &reuse_roll, &cwd);
    }
    assert!(list_ids(&home, &data_dir).contains(&t_done));
    assert!(get_task_detail_with_data_dir(&home, &data_dir, None, &t_done).is_ok());
    {
        let conn = Connection::open(home.join("state_5.sqlite")).unwrap();
        conn.execute("DELETE FROM threads WHERE id = ?1", [&t_done])
            .unwrap();
    }
    assert!(!list_ids(&home, &data_dir).contains(&t_done));

    // 全部失败/中止时不创建标记文件。
    let other_data = tmp.path().join("cxs-data-fail-only");
    assert_eq!(
        record_successful_deletes(&other_data, &outcomes[1..]).unwrap(),
        0
    );
    assert!(!other_data.exists());

    // 损坏或结构不符的标记文件静默回退空集合，不影响只读列表。
    fs::write(&tomb_path, b"{broken-json").unwrap();
    assert!(list_ids(&home, &data_dir).contains(&t_done));
    fs::write(&tomb_path, b"{\"version\":1}").unwrap();
    assert!(list_ids(&home, &data_dir).contains(&t_done));
}

#[test]
fn queue_cancel_only_done_pending_and_preserves_history_and_flags() {
    let tmp = tempfile::TempDir::new().unwrap();
    let data_dir = tmp.path().join("cxs-data");
    fs::create_dir_all(&data_dir).unwrap();
    let history_path = data_dir.join(HISTORY_FILE);
    fs::write(&history_path, b"synthetic-history-line-keep\n").unwrap();

    let t_done = uuid::Uuid::new_v4().to_string();
    let t_done_v = uuid::Uuid::new_v4().to_string();
    let t_fail = uuid::Uuid::new_v4().to_string();
    let t_abort = uuid::Uuid::new_v4().to_string();
    let t_keep = uuid::Uuid::new_v4().to_string();

    let mut ar = AutoRepair::load(&data_dir);
    ar.queue.items = vec![
        mk_item(&t_done, QueueStatus::Pending, false),
        mk_item(&t_done_v, QueueStatus::Pending, true),
        mk_item(&t_fail, QueueStatus::Pending, true),
        mk_item(&t_abort, QueueStatus::Pending, false),
        mk_item(&t_keep, QueueStatus::Pending, false),
        mk_item(&t_done, QueueStatus::Done, false),
    ];

    let outcomes = [
        outcome(&t_done, BatchItemStatus::Done),
        outcome(&t_done_v, BatchItemStatus::Done),
        outcome(&t_fail, BatchItemStatus::Failed),
        outcome(&t_abort, BatchItemStatus::Aborted),
    ];
    let removed = ar.cancel_succeeded_deletes(&outcomes);
    assert_eq!(removed, 2);

    // 普通 Pending 与 requiresValidation Pending 都被取消（不是放行）；Done 状态项不误删。
    assert_eq!(
        ar.queue
            .items
            .iter()
            .filter(|i| i.thread_id == t_done)
            .count(),
        1
    );
    assert_eq!(
        ar.queue
            .items
            .iter()
            .filter(|i| i.thread_id == t_done_v)
            .count(),
        0
    );
    let fail_item = ar
        .queue
        .items
        .iter()
        .find(|i| i.thread_id == t_fail)
        .unwrap();
    assert_eq!(fail_item.status, QueueStatus::Pending);
    assert!(
        fail_item.requires_validation,
        "失败任务不得被自动放行 requiresValidation"
    );
    assert!(ar.queue.items.iter().any(|i| i.thread_id == t_abort));
    assert!(ar.queue.items.iter().any(|i| i.thread_id == t_keep));

    ar.save();
    let reloaded = AutoRepair::load(&data_dir);
    assert_eq!(reloaded.queue.items.len(), 3);
    let loaded_fail = reloaded
        .queue
        .items
        .iter()
        .find(|i| i.thread_id == t_fail)
        .unwrap();
    assert_eq!(loaded_fail.status, QueueStatus::Pending);
    assert!(loaded_fail.requires_validation);

    // 修复历史文件完全不被触碰。
    assert_eq!(
        fs::read_to_string(&history_path).unwrap(),
        "synthetic-history-line-keep\n"
    );

    // 只处理失败/中止 outcomes 时队列零变更。
    let mut ar2 = AutoRepair::load(&data_dir);
    let before_len = ar2.queue.items.len();
    assert_eq!(ar2.cancel_succeeded_deletes(&outcomes[2..]), 0);
    assert_eq!(ar2.queue.items.len(), before_len);

    // 队列文件只含预期元数据，不含本机临时路径或正文标记。
    let qtext = fs::read_to_string(data_dir.join(QUEUE_FILE)).unwrap();
    assert_no_leak(&qtext, &[&tmp.path().to_string_lossy(), SECRET_MARKER]);
}

const ISO_DISABLE_ARGS: &[&str] = &[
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

fn iso_envs(home: &Path) -> Vec<(String, String)> {
    let s = home.to_string_lossy().into_owned();
    vec![
        ("CODEX_HOME".to_string(), s.clone()),
        ("HOME".to_string(), s),
        (
            "OPENAI_API_KEY".to_string(),
            "sk-loopback-dummy".to_string(),
        ),
    ]
}

fn write_rich_rollout(path: &Path, tid: &str, cwd: &Path, compressed: bool) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let settings = json!({
        "model": "source-model", "model_provider_id": "openai", "cwd": cwd,
        "reasoning_effort": "medium", "approval_policy": "never", "approvals_reviewer": "user",
        "permission_profile": { "type": "disabled" },
        "collaboration_mode": { "mode": "default", "settings": { "model": "source-model" } }
    });
    let lines = [
        json!({
            "timestamp": "2026-01-01T00:00:00Z", "ordinal": 0, "type": "session_meta",
            "payload": {
                "id": tid, "session_id": tid, "timestamp": "2026-01-01T00:00:00Z",
                "cwd": cwd, "runtime_workspace_roots": [cwd],
                "originator": "Codex Desktop", "cli_version": "0.179.0",
                "source": "vscode", "thread_source": "user", "model_provider": "openai",
                "base_instructions": {
                    "text": "You are Codex.",
                    "provenance": { "type": "model", "model": "source-model" }
                },
                "history_mode": "paginated"
            }
        })
        .to_string(),
        json!({
            "timestamp": "2026-01-01T00:00:01Z", "ordinal": 1, "type": "response_item",
            "payload": { "type": "message", "role": "user",
                "content": [{ "type": "input_text", "text": SECRET_MARKER }] }
        })
        .to_string(),
        json!({
            "timestamp": "2026-01-01T00:00:02Z", "ordinal": 2, "type": "event_msg",
            "payload": { "type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings }
        })
        .to_string(),
    ];
    let text = format!("{}\n{}\n{}\n", lines[0], lines[1], lines[2]);
    if compressed {
        fs::write(path, zstd::stream::encode_all(text.as_bytes(), 3).unwrap()).unwrap();
    } else {
        fs::write(path, text).unwrap();
    }
}

fn insert_real_thread(conn: &Connection, tid: &str, rollout: &Path, cwd: &Path) {
    let cols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(threads)").unwrap();
        stmt.query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let candidates = [
        ("id", rusqlite::types::Value::from(tid.to_string())),
        (
            "rollout_path",
            rusqlite::types::Value::from(rollout.to_string_lossy().into_owned()),
        ),
        (
            "model_provider",
            rusqlite::types::Value::from("openai".to_string()),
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
            rusqlite::types::Value::from("synthetic-delete".to_string()),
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
        ("tokens_used", rusqlite::types::Value::from(0)),
    ];
    let chosen: Vec<_> = candidates
        .into_iter()
        .filter(|(k, _)| cols.iter().any(|c| c == k))
        .collect();
    let names: Vec<&str> = chosen.iter().map(|(k, _)| *k).collect();
    let ph: Vec<String> = (1..=chosen.len()).map(|i| format!("?{i}")).collect();
    let sql = format!(
        "INSERT INTO threads ({}) VALUES ({})",
        names.join(", "),
        ph.join(", ")
    );
    conn.execute(
        &sql,
        rusqlite::params_from_iter(chosen.into_iter().map(|(_, v)| v)),
    )
    .unwrap();
}

fn db_row_count(home: &Path, tid: &str) -> i64 {
    Connection::open(home.join("state_5.sqlite"))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM threads WHERE id = ?1", [tid], |r| {
            r.get(0)
        })
        .unwrap()
}

#[test]
#[ignore = "显式运行：本机真实 codex.exe app-server 隔离端到端 thread/delete（纯合成任务）"]
fn real_appserver_delete_end_to_end() {
    let Some(codex_exe) =
        appserver::default_install_root().and_then(|root| appserver::find_codex_exe(&root))
    else {
        eprintln!("未找到本机捆绑 codex.exe，跳过真实隔离删除测试");
        return;
    };
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path().join("codex-home");
    let data_dir = tmp.path().join("cxs-data");
    let cwd = tmp.path().join("workspace");
    fs::create_dir_all(home.join("sessions")).unwrap();
    fs::create_dir_all(&cwd).unwrap();
    fs::write(
        home.join("config.toml"),
        b"model_provider = \"openai\"\nmodel = \"gpt-5\"\n",
    )
    .unwrap();

    // 1) 官方 app-server 在临时 CODEX_HOME 初始化真实 state_5 schema。
    {
        let init_client =
            AppServerClient::spawn_with_args(&codex_exe, &home, &iso_envs(&home), ISO_DISABLE_ARGS)
                .unwrap();
        drop(init_client);
    }
    assert!(home.join("state_5.sqlite").is_file());

    let t_del = uuid::Uuid::new_v4().to_string();
    let t_zst = uuid::Uuid::new_v4().to_string();
    let t_fail = uuid::Uuid::new_v4().to_string();
    let t_abort = uuid::Uuid::new_v4().to_string();
    let t_orphan = uuid::Uuid::new_v4().to_string();

    let roll_del = home.join(format!(
        "sessions/rollout-2026-01-01T00-00-00-{t_del}.jsonl"
    ));
    let roll_zst = home.join(format!(
        "sessions/rollout-2026-01-01T00-00-00-{t_zst}.jsonl.zst"
    ));
    let roll_fail = home.join(format!(
        "sessions/rollout-2026-01-01T00-00-00-{t_fail}.jsonl"
    ));
    let roll_abort = home.join(format!(
        "sessions/rollout-2026-01-01T00-00-00-{t_abort}.jsonl"
    ));
    let roll_orphan = home.join(format!(
        "sessions/rollout-2026-01-01T00-00-00-{t_orphan}.jsonl"
    ));

    write_rich_rollout(&roll_del, &t_del, &cwd, false);
    write_rich_rollout(&roll_zst, &t_zst, &cwd, true);
    write_rich_rollout(&roll_fail, &t_fail, &cwd, false);
    write_rich_rollout(&roll_abort, &t_abort, &cwd, false);
    write_rich_rollout(&roll_orphan, &t_orphan, &cwd, false);
    {
        let conn = Connection::open(home.join("state_5.sqlite")).unwrap();
        insert_real_thread(&conn, &t_del, &roll_del, &cwd);
        insert_real_thread(&conn, &t_zst, &roll_zst, &cwd);
        insert_real_thread(&conn, &t_fail, &roll_fail, &cwd);
        insert_real_thread(&conn, &t_abort, &roll_abort, &cwd);
    }
    assert_eq!(db_row_count(&home, &t_del), 1);
    assert_eq!(db_row_count(&home, &t_zst), 1);
    assert!(roll_del.is_file() && roll_zst.is_file());

    let mut client =
        AppServerClient::spawn_with_args(&codex_exe, &home, &iso_envs(&home), ISO_DISABLE_ARGS)
            .unwrap();

    // 预先删除一次 t_fail（官方删除文件+行），稍后批处理内再删即触发真实官方 API 失败。
    client.delete_thread(&t_fail).unwrap();
    assert_eq!(db_row_count(&home, &t_fail), 0);
    assert!(!roll_fail.exists());

    // 队列预置 Pending 项与历史哨兵。
    fs::create_dir_all(&data_dir).unwrap();
    let history_path = data_dir.join(HISTORY_FILE);
    fs::write(&history_path, b"keep-history-line\n").unwrap();
    let mut ar = AutoRepair::load(&data_dir);
    ar.queue.items = vec![
        mk_item(&t_del, QueueStatus::Pending, false),
        mk_item(&t_fail, QueueStatus::Pending, true),
        mk_item(&t_abort, QueueStatus::Pending, false),
    ];
    ar.save();

    // 真实批处理：前 3 项调官方 thread/delete，第 4 项因探测 busy 走真实 Aborted 分支。
    let mut probe_calls = 0usize;
    let ids = [
        t_del.clone(),
        t_zst.clone(),
        t_fail.clone(),
        t_abort.clone(),
    ];
    let outcomes = appserver::run_batch_with_probe(
        &ids,
        || {
            probe_calls += 1;
            probe_calls > 3
        },
        |tid| {
            client.delete_thread(tid)?;
            Ok(None)
        },
    );
    drop(client);

    let st = |tid: &str| outcomes.iter().find(|o| o.thread_id == tid).unwrap().status;
    assert_eq!(st(&t_del), BatchItemStatus::Done);
    assert_eq!(
        st(&t_fail),
        BatchItemStatus::Failed,
        "重复官方删除应返回真实失败"
    );
    assert_eq!(st(&t_abort), BatchItemStatus::Aborted);

    // 官方删除后的实证状态记录（供报告引用）。
    eprintln!(
        "OFFICIAL_DELETE_EVIDENCE plain_done: db_rows={} jsonl_exists={} | zst: status={:?} db_rows={} zst_exists={}",
        db_row_count(&home, &t_del),
        roll_del.exists(),
        st(&t_zst),
        db_row_count(&home, &t_zst),
        roll_zst.exists(),
    );
    assert_eq!(db_row_count(&home, &t_del), 0);
    assert!(!roll_del.exists());

    // 在真实删除完成后的任务上放置残留孤立分片（含 .zst），验证孤立兜底先复活、打标后不复活。
    let residual = home.join(format!(
        "sessions/rollout-2026-01-03T00-00-00-{t_del}_leftover.jsonl.zst"
    ));
    write_rich_rollout(&residual, &t_del, &cwd, true);
    assert!(
        list_ids(&home, &data_dir).contains(&t_del),
        "未打标前孤立残留会被兜底列出"
    );

    // 与 commands::manage_codex_tasks 相同的核心处理顺序（生产由 ExecutionGate 包裹）。
    let added = record_successful_deletes(&data_dir, &outcomes).unwrap();
    let expected_added = 1 + usize::from(st(&t_zst) == BatchItemStatus::Done);
    assert_eq!(added, expected_added);
    assert_eq!(ar.cancel_succeeded_deletes(&outcomes), 1);
    ar.save();

    let after = list_ids(&home, &data_dir);
    assert!(!after.contains(&t_del), "删除成功后不得因残留孤立分片复活");
    assert!(!after.contains(&t_zst) || st(&t_zst) != BatchItemStatus::Done);
    assert!(get_task_detail_with_data_dir(&home, &data_dir, None, &t_del).is_err());
    assert!(after.contains(&t_orphan), "本来未入索引的孤立分片仍应列出");
    assert!(after.contains(&t_abort), "中止任务仍在索引中应保留");
    if db_row_count(&home, &t_fail) == 0 && residual_exists(&home, &t_fail) {
        assert!(after.contains(&t_fail), "失败删除不得用标记隐藏残留分片");
    }

    let reloaded = AutoRepair::load(&data_dir);
    assert!(reloaded.queue.items.iter().all(|i| i.thread_id != t_del));
    let f_item = reloaded
        .queue
        .items
        .iter()
        .find(|i| i.thread_id == t_fail)
        .unwrap();
    assert_eq!(f_item.status, QueueStatus::Pending);
    assert!(f_item.requires_validation);
    assert!(reloaded.queue.items.iter().any(|i| i.thread_id == t_abort));
    assert_eq!(
        fs::read_to_string(&history_path).unwrap(),
        "keep-history-line\n"
    );

    // 标记只含成功删除的 UUID，不含失败/中止/孤立任务与路径/正文。
    let tomb_raw = fs::read_to_string(data_dir.join(TOMBSTONE_FILE)).unwrap();
    let tomb_ids: Vec<String> = serde_json::from_str(&tomb_raw).unwrap();
    assert!(tomb_ids.contains(&t_del));
    assert!(
        !tomb_ids.contains(&t_fail)
            && !tomb_ids.contains(&t_abort)
            && !tomb_ids.contains(&t_orphan)
    );
    assert_no_leak(&tomb_raw, &[&tmp.path().to_string_lossy(), SECRET_MARKER]);

    // 重复处理幂等。
    assert_eq!(record_successful_deletes(&data_dir, &outcomes).unwrap(), 0);
    assert_eq!(ar.cancel_succeeded_deletes(&outcomes), 0);
    assert_eq!(list_ids(&home, &data_dir), list_ids(&home, &data_dir));

    // UUID 重用：同一 tid 重新入索引后作为新任务正常展示。
    let new_roll = home.join(format!(
        "sessions/rollout-2026-04-01T00-00-00-{t_del}_new.jsonl"
    ));
    write_rich_rollout(&new_roll, &t_del, &cwd, false);
    {
        let conn = Connection::open(home.join("state_5.sqlite")).unwrap();
        insert_real_thread(&conn, &t_del, &new_roll, &cwd);
    }
    assert!(list_ids(&home, &data_dir).contains(&t_del));
}

fn residual_exists(home: &Path, tid: &str) -> bool {
    walkdir_contains(&home.join("sessions"), tid)
}

fn walkdir_contains(dir: &Path, tid: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let p = e.path();
        if p.is_dir() {
            walkdir_contains(&p, tid)
        } else {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().contains(tid))
        }
    })
}
