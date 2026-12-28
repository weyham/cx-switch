//! 任务修复队列：队列持久化、显式入队、离线执行、兼容保护与进程分类。不触碰真实 `~/.codex`。

use std::collections::HashSet;
use std::io::Write;

use halcyon_core::auto_repair::{
    classify_codex_process_with_cmd, AutoRepair, CodexProcessKind, QueueStatus, RepairKinds,
    RepairRecord,
};
use halcyon_core::rewrite::ModelInfo;
use serde_json::{json, Value};
use tempfile::TempDir;

fn write_global_state_sqlite(home: &std::path::Path, rows: &[(&str, &str, Value)]) {
    let db = home.join(".codex-global-state.sqlite");
    let _ = std::fs::remove_file(&db);
    let conn = rusqlite::Connection::open(db).unwrap();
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

fn info(model: &str) -> ModelInfo {
    ModelInfo {
        default_model: model.to_string(),
        default_provider: "custom".to_string(),
        available_models: HashSet::from([model.to_string()]),
    }
}

/// 写一个权威模型与目录不匹配的 rollout，返回 sessions_root。
fn mismatching_sessions(dir: &TempDir, thread_id: &str) -> std::path::PathBuf {
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "model_provider = \"custom\"\nmodel = \"k3\"\n\n[model_providers.custom]\nname = \"Custom\"\nbase_url = \"http://127.0.0.1:9999/v1\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
    )
    .unwrap();
    let path = sessions.join(format!("rollout-{thread_id}.jsonl"));
    let mut file = std::fs::File::create(&path).unwrap();
    let meta = json!({
        "timestamp": "2026-10-04T00:00:00Z",
        "type": "session_meta",
        "payload": {
            "id": thread_id,
            "model_provider": "custom",
            "cwd": "/workspace/demo",
            "base_instructions": { "provenance": { "model": "deepseek-flash" } }
        }
    });
    let event = json!({
        "timestamp": "2026-10-04T00:00:01Z",
        "type": "event_msg",
        "payload": {
            "type": "thread_settings_applied",
            "thread_id": thread_id,
            "thread_settings": { "model": "deepseek-flash" }
        }
    });
    writeln!(file, "{}", serde_json::to_string(&meta).unwrap()).unwrap();
    writeln!(file, "{}", serde_json::to_string(&event).unwrap()).unwrap();
    // 自动修复只处理「有项目归属」的线程：
    // fixture 必须带项目归属，否则 plan() 会按设计把它们过滤掉。
    let mut assignments = serde_json::Map::new();
    assignments.insert(
        thread_id.to_string(),
        json!({ "projectKind": "local", "projectId": "p-test" }),
    );
    write_global_state_sqlite(
        dir.path(),
        &[
            (
                "global",
                "local-projects",
                json!([ { "id": "p-test", "name": "proj-test" } ]),
            ),
            (
                "global",
                "thread-project-assignments",
                Value::Object(assignments),
            ),
        ],
    );
    sessions
}

#[test]
fn load_discards_legacy_automatic_items_and_persists_clean_queue() {
    let dir = TempDir::new().unwrap();
    let queue_path = dir.path().join("auto-repair-queue.json");
    let raw = json!({
        "targetModel": "same",
        "targetProvider": "openai",
        "retryAfterMs": 0,
        "items": [
            {
                "threadId": "legacy-auto",
                "status": "pending",
                "automatic": true,
                "retryAfterMs": 0,
                "kinds": { "model": true, "migration": false, "roots": false, "lineage": false, "images": false }
            },
            {
                "threadId": "manual-item",
                "status": "pending",
                "automatic": false,
                "retryAfterMs": 0,
                "kinds": { "model": false, "migration": false, "roots": true, "lineage": false, "images": false }
            }
        ]
    });
    std::fs::write(&queue_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();

    let ar = AutoRepair::load(dir.path());
    assert_eq!(ar.queue.items.len(), 1);
    assert_eq!(ar.queue.items[0].thread_id, "manual-item");
    assert!(!ar.queue.items[0].automatic);

    // 必须立即落盘清理，确保旧自动项不会残留
    let persisted: Value =
        serde_json::from_str(&std::fs::read_to_string(&queue_path).unwrap()).unwrap();
    let items = persisted["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["threadId"], "manual-item");
}

#[test]
fn config_with_legacy_auto_repair_include_unowned_still_loads() {
    let dir = TempDir::new().unwrap();
    let cfg_path = dir.path().join("config.json");
    std::fs::write(
        &cfg_path,
        json!({
            "listen": "127.0.0.1:8788",
            "log_level": "info",
            "entries": {},
            "orphan_header": true,
            "auto_repair_include_unowned": true
        })
        .to_string(),
    )
    .unwrap();
    let loaded = halcyon_core::config::load_json(&cfg_path).expect("旧配置字段不得导致加载失败");
    assert_eq!(loaded.listen, "127.0.0.1:8788");
}

#[test]
fn provider_switch_discards_old_model_jobs_but_preserves_other_repairs() {
    let dir = TempDir::new().unwrap();
    let sessions = mismatching_sessions(&dir, "provider-switch");
    let mut ar = AutoRepair::load(dir.path());
    let tasks = halcyon_core::unified_scan::scan_all_with_options(
        dir.path(),
        &sessions,
        &info("same"),
        false,
    );
    assert_eq!(ar.enqueue_unified(&info("same"), &tasks), 1);
    ar.queue.items[0].kinds.roots = true;
    ar.save();

    let mut ar = AutoRepair::load(dir.path());
    let mut target = info("same");
    target.default_provider = "openai".into();
    let tasks =
        halcyon_core::unified_scan::scan_all_with_options(dir.path(), &sessions, &target, false);
    assert_eq!(ar.enqueue_unified(&target, &tasks), 0);
    assert_eq!(ar.queue.target_provider, "openai");
    assert_eq!(ar.queue.pending_count(), 1);
    assert!(ar.queue.items[0].kinds.roots);
    assert!(!ar.queue.items[0].kinds.model);
}

#[test]
fn manual_enqueue_retargets_on_new_default() {
    let dir = TempDir::new().unwrap();
    let sessions = mismatching_sessions(&dir, "01queue-test-id");
    let mut ar = AutoRepair::load(dir.path());

    let tasks = halcyon_core::unified_scan::scan_all_with_options(
        dir.path(),
        &sessions,
        &info("glm-5.3"),
        false,
    );
    assert_eq!(ar.enqueue_unified(&info("glm-5.3"), &tasks), 1);
    assert_eq!(ar.queue.target_model, "glm-5.3");
    assert_eq!(ar.queue.pending_count(), 1);

    // 目标模型再次变化：显式重新入队时替换旧的目标模型待执行项
    let tasks = halcyon_core::unified_scan::scan_all_with_options(
        dir.path(),
        &sessions,
        &info("k3"),
        false,
    );
    assert_eq!(ar.enqueue_unified(&info("k3"), &tasks), 1);
    assert_eq!(ar.queue.target_model, "k3");
    assert_eq!(ar.queue.pending_count(), 1);
    assert_eq!(ar.queue.items.len(), 1, "旧 Pending 不应残留");
}

#[test]
fn migration_requires_explicit_confirmation_target() {
    let dir = TempDir::new().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let sessions = mismatching_sessions(&dir, &id);
    let path = sessions.join(format!("rollout-{id}.jsonl"));
    // 将 rollout fixture 改为受支持的 halcyon 供应商
    let text = std::fs::read_to_string(&path)
        .unwrap()
        .replace(
            r#""model_provider":"custom""#,
            r#""model_provider":"halcyon""#,
        )
        .replace("deepseek-flash", "hcy-demo/old");
    std::fs::write(&path, text).unwrap();
    let db = rusqlite::Connection::open(dir.path().join("state_5.sqlite")).unwrap();
    db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, model_provider TEXT, model TEXT, cwd TEXT, reasoning_effort TEXT, archived INTEGER, rollout_path TEXT, project_id TEXT, thread_source TEXT)").unwrap();
    db.execute(
        "INSERT INTO threads VALUES(?1,'halcyon','hcy-demo/old','demo','high',0,?2,NULL,NULL)",
        rusqlite::params![id, path.to_str()],
    )
    .unwrap();
    let mut ar = AutoRepair::load(dir.path());
    let mut target = info("same");
    target.default_provider = "openai".into();
    target.available_models.insert("hcy-demo/old".to_string());
    // 纯提供商差异不再进入统一修复扫描，避免把其他提供商的任务误标为待修复。
    let scanned =
        halcyon_core::unified_scan::scan_all_with_options(dir.path(), &sessions, &target, false);
    assert!(
        scanned.is_empty(),
        "纯提供商差异不应出现在修复扫描中: {scanned:?}"
    );
    let tasks = vec![halcyon_core::unified_scan::UnifiedTask {
        thread_id: id.clone(),
        title: None,
        project: None,
        model_mismatch: Some("hcy-demo/old".to_string()),
        provider_mismatch: Some("halcyon".to_string()),
        provider_issue_kind: None,
        can_migrate: true,
        archived: false,
        stale_roots: vec![halcyon_core::roots_repair::StaleRoot {
            path: "gone".to_string(),
            action: halcyon_core::roots_repair::RootAction::Remove,
        }],
        lineage_breaks: vec![],
        oversized_images: 3,
        project_source: None,
        parent_thread_id: None,
        cwd_exists: None,
    }];
    // 「修复」流程绝不入队跨提供商迁移、跨提供商模型切换或离线图片瘦身，
    // 但会正常保留并入队同一任务上的目录失效等独立修复项。
    assert_eq!(ar.enqueue_unified(&target, &tasks), 1);
    assert_eq!(ar.queue.items.len(), 1);
    assert!(!ar.queue.items[0].kinds.migration);
    assert!(!ar.queue.items[0].kinds.model);
    assert!(ar.queue.items[0].kinds.roots);
    assert!(!ar.queue.items[0].kinds.images);
    assert!(!ar.queue.items[0].automatic);
    assert_eq!(ar.queue.items[0].migration_from, None);
    ar.save();

    let mut ar = AutoRepair::load(dir.path());
    assert!(ar.cancel(&id));
    assert!(ar.queue.items.is_empty());

    // 纯超大历史图片任务不再通过 enqueue_unified 入队。
    let img_only = vec![halcyon_core::unified_scan::UnifiedTask {
        thread_id: id.clone(),
        title: None,
        project: None,
        model_mismatch: None,
        provider_mismatch: None,
        provider_issue_kind: None,
        can_migrate: false,
        archived: false,
        stale_roots: vec![],
        lineage_breaks: vec![],
        oversized_images: 3,
        project_source: None,
        parent_thread_id: None,
        cwd_exists: None,
    }];
    assert_eq!(ar.enqueue_unified(&target, &img_only), 0);
    assert!(ar.queue.items.is_empty());

    // 纯跨提供商任务（无独立修复项）不会被「修复」流程入队。
    let pure_provider_task = vec![halcyon_core::unified_scan::UnifiedTask {
        thread_id: id,
        title: None,
        project: None,
        model_mismatch: None,
        provider_mismatch: Some("halcyon".to_string()),
        provider_issue_kind: None,
        can_migrate: true,
        archived: false,
        stale_roots: vec![],
        lineage_breaks: vec![],
        oversized_images: 0,
        project_source: None,
        parent_thread_id: None,
        cwd_exists: None,
    }];
    assert_eq!(ar.enqueue_unified(&target, &pure_provider_task), 0);
    assert!(ar.queue.items.is_empty());
}

#[test]
fn writer_wait_does_not_block_other_tasks() {
    let dir = TempDir::new().unwrap();
    let mut ar = AutoRepair::load(dir.path());
    let sessions = mismatching_sessions(&dir, "two");
    let tasks = halcyon_core::unified_scan::scan_all_with_options(
        dir.path(),
        &sessions,
        &info("new"),
        false,
    );
    ar.enqueue_unified(&info("new"), &tasks);
    let mut busy = ar.queue.items[0].clone();
    busy.thread_id = "one".to_string();
    busy.retry_after_ms = 100;
    ar.queue.items.push(busy);
    ar.save();
    let ar = AutoRepair::load(dir.path());
    assert_eq!(ar.queue.ready_count(99), 1);
    assert_eq!(ar.queue.ready_count(100), 2);
}

#[test]
fn cancel_and_persistence_roundtrip() {
    let dir = TempDir::new().unwrap();
    let sessions = mismatching_sessions(&dir, "01queue-persist-id");
    {
        let mut ar = AutoRepair::load(dir.path());
        let tasks = halcyon_core::unified_scan::scan_all_with_options(
            dir.path(),
            &sessions,
            &info("glm-5.3"),
            false,
        );
        ar.enqueue_unified(&info("glm-5.3"), &tasks);
        assert!(ar.cancel("01queue-persist-id"));
        assert!(!ar.cancel("01queue-persist-id"), "已移除的不能重复取消");
        ar.save();
    }
    // 取消 = 从队列移除（跳过本轮）；队列不沉淀任何已完结状态
    let ar = AutoRepair::load(dir.path());
    assert_eq!(ar.queue.items.len(), 0);
    assert_eq!(ar.queue.pending_count(), 0);
}

#[test]
fn classify_process_kinds() {
    let desktop = "C:\\Users\\u\\AppData\\Local\\OpenAI\\Codex\\codex.exe";
    let cli = "C:\\Users\\u\\AppData\\Local\\OpenAI\\Codex\\bin\\abc123\\codex.exe";
    let sandbox = "C:\\Users\\u\\AppData\\Local\\OpenAI\\Codex\\codex-windows-sandbox-service.exe";
    let cua =
        "C:\\Users\\u\\AppData\\Local\\OpenAI\\Codex\\runtimes\\x\\codex-computer-use-swift.exe";
    let halcyon = "F:\\Apps\\Halcyon\\halcyon.exe";
    let cx_switch = "F:\\Apps\\CodexSwitch\\cx-switch.exe";
    let other = "C:\\Windows\\System32\\notepad.exe";
    assert_eq!(
        classify_codex_process_with_cmd(desktop, desktop),
        CodexProcessKind::Interactive
    );
    assert_eq!(
        classify_codex_process_with_cmd(cli, cli),
        CodexProcessKind::Interactive
    );
    assert_eq!(
        classify_codex_process_with_cmd(sandbox, sandbox),
        CodexProcessKind::Helper
    );
    assert_eq!(
        classify_codex_process_with_cmd(cua, cua),
        CodexProcessKind::Helper
    );
    assert_eq!(
        classify_codex_process_with_cmd(halcyon, halcyon),
        CodexProcessKind::Helper
    );
    assert_eq!(
        classify_codex_process_with_cmd(cx_switch, cx_switch),
        CodexProcessKind::Helper
    );
    assert_eq!(
        classify_codex_process_with_cmd(other, other),
        CodexProcessKind::Other
    );
}

#[test]
fn classify_chatgpt_desktop_main_and_helpers() {
    let main = "C:\\Program Files\\WindowsApps\\OpenAI.Codex_26.1218\\app\\ChatGPT.exe";
    assert_eq!(
        classify_codex_process_with_cmd(main, main),
        CodexProcessKind::Interactive
    );
    assert_eq!(
        classify_codex_process_with_cmd(main, &format!("{main} --type=renderer")),
        CodexProcessKind::Helper
    );

    let server = "C:\\Program Files\\WindowsApps\\OpenAI.Codex_26.1218\\app\\resources\\codex.exe";
    assert_eq!(
        classify_codex_process_with_cmd(server, &format!("{server} app-server --listen stdio://")),
        CodexProcessKind::AppServer
    );
    assert_eq!(
        classify_codex_process_with_cmd("ChatGPT.exe", "ChatGPT.exe"),
        CodexProcessKind::Interactive
    );
    assert_eq!(
        classify_codex_process_with_cmd("/opt/tools/codex", "/opt/tools/codex"),
        CodexProcessKind::Interactive
    );
}

#[test]
fn resume_is_metadata_only_and_keeps_provider() {
    let params =
        halcyon_core::appserver::resume_params("thread-1", Some("k3.1-pro"), Some("custom"), None);
    assert_eq!(params["threadId"], "thread-1");
    assert_eq!(params["excludeTurns"], true);
    assert!(params.get("includeTurns").is_none());
    assert_eq!(params["model"], "k3.1-pro");
    assert_eq!(params["modelProvider"], "custom");
}

#[test]
fn find_codex_exe_picks_newest_hash_dir() {
    let dir = TempDir::new().unwrap();
    for (name, sleep_ms) in [("aaa", 0u64), ("bbb", 30u64)] {
        let exe_dir = dir.path().join("bin").join(name);
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::write(exe_dir.join("codex.exe"), b"x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
    }
    let found = halcyon_core::appserver::find_codex_exe(dir.path()).unwrap();
    // 按路径分量比较：写死 "bin\\bbb\\codex.exe" 只在 Windows 成立，
    // macOS 上分隔符不同会误判（2026-10-07 macOS CI 实测）。
    assert_eq!(
        found.file_name().and_then(|n| n.to_str()),
        Some("codex.exe"),
        "应选中 codex.exe: {found:?}"
    );
    assert_eq!(
        found
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str()),
        Some("bbb"),
        "应取 mtime 最新: {found:?}"
    );
}

#[test]
fn repair_history_appends_and_loads_in_order() {
    let dir = TempDir::new().unwrap();
    let ar = AutoRepair::load(dir.path());
    for (i, outcome) in ["done", "failed"].iter().enumerate() {
        ar.append_history(&RepairRecord {
            thread_id: format!("t-{i}"),
            title: Some(format!("任务{i}")),
            project: Some("proj".to_string()),
            kinds: RepairKinds {
                model: true,
                migration: false,
                roots: true,
                lineage: true,
                images: true,
                cwd: false,
            },
            outcome: outcome.to_string(),
            details: vec![format!("明细{i}")],
            executed_at: "2026-10-06 01:00:00".to_string(),
            elapsed_ms: None,
            project_source: None,
            target_cwd: None,
        });
    }
    let records = AutoRepair::load_history(dir.path());
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].thread_id, "t-0");
    assert_eq!(records[1].outcome, "failed");
    assert_eq!(records[1].details[0], "明细1");
    assert!(records[1].kinds.model && records[1].kinds.roots);
    // 损坏行容错：整文件不是 JSONL 时回退为空，不报错
    std::fs::write(dir.path().join("repair-history.jsonl"), "not json\n").ok();
    let records2 = AutoRepair::load_history(dir.path());
    assert!(records2.is_empty(), "坏文件整体回退为空，不报错");
}

#[test]
fn enqueue_unified_ignores_tasks_without_offline_issues() {
    // 统一扫描只产出离线问题；没有离线问题的任务不得入队，入队项也不应
    // 再带有历史遗留的 entries 修复类型。
    use halcyon_core::unified_scan::UnifiedTask;
    let dir = TempDir::new().unwrap();
    let mut ar = AutoRepair::load(dir.path());
    let task = |tid: &str, model: Option<String>| UnifiedTask {
        thread_id: tid.to_string(),
        title: None,
        project: None,
        model_mismatch: model,
        provider_mismatch: None,
        provider_issue_kind: None,
        can_migrate: false,
        archived: false,
        stale_roots: vec![],
        lineage_breaks: vec![],
        oversized_images: 0,
        project_source: None,
        parent_thread_id: None,
        cwd_exists: None,
    };
    let mut conflicting = task("t-with-provider-conflict", Some("old-model".into()));
    conflicting.provider_mismatch = Some("other".into());
    let mut archived_unified = task("t-archived", Some("deepseek-flash".to_string()));
    archived_unified.archived = true;
    let touched = ar.enqueue_unified(
        &info("k3"),
        &[
            task("t-no-offline-issue", None),
            task("t-with-model", Some("deepseek-flash".to_string())),
            conflicting,
            archived_unified,
        ],
    );
    assert_eq!(touched, 1, "没有离线问题的任务不得入队");
    let item = &ar.queue.items[0];
    assert_eq!(item.thread_id, "t-with-model");
    assert!(item.kinds.model);
}

#[test]
fn enqueue_unified_rejects_mismatched_provider_model_and_keeps_independent_repairs() {
    let dir = TempDir::new().unwrap();
    let mut ar = AutoRepair::load(dir.path());
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "hcy-demo/m-1".to_string();
    ar.queue.retry_after_ms = 999_999;
    ar.queue.items = vec![
        halcyon_core::auto_repair::QueueItem {
            thread_id: "t-model-only".to_string(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: None,
            target_model: None,
            automatic: false,
            retry_after_ms: 123,
            kinds: RepairKinds::model_only(),
            target_cwd: None,
            requires_validation: false,
        },
        halcyon_core::auto_repair::QueueItem {
            thread_id: "t-mixed".to_string(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: Some("halcyon".to_string()),
            target_provider: None,
            target_model: None,
            automatic: false,
            retry_after_ms: 456,
            kinds: RepairKinds {
                model: true,
                migration: true,
                roots: false,
                lineage: false,
                images: true,
                cwd: false,
            },
            target_cwd: None,
            requires_validation: false,
        },
    ];

    let dirty_openai = ModelInfo {
        default_provider: "openai".to_string(),
        default_model: "hcy-demo/m-1".to_string(),
        available_models: HashSet::new(),
    };
    let dummy_task = halcyon_core::unified_scan::UnifiedTask {
        thread_id: "t-new".to_string(),
        title: None,
        project: None,
        model_mismatch: Some("gpt-5".to_string()),
        provider_mismatch: None,
        provider_issue_kind: None,
        can_migrate: false,
        archived: false,
        stale_roots: vec![],
        lineage_breaks: vec![],
        oversized_images: 0,
        project_source: None,
        parent_thread_id: None,
        cwd_exists: None,
    };
    assert_eq!(ar.enqueue_unified(&dirty_openai, &[dummy_task]), 0);
    assert_eq!(ar.queue.retry_after_ms, 0);
    assert_eq!(ar.queue.items.len(), 1, "仅保留含独立修复类型的条目");
    let kept = &ar.queue.items[0];
    assert_eq!(kept.thread_id, "t-mixed");
    assert!(!kept.kinds.model);
    assert!(!kept.kinds.migration);
    assert!(kept.kinds.images);
    assert!(kept.migration_from.is_none());
    assert_eq!(kept.retry_after_ms, 0);

    // halcyon + 非 hcy-* 模型同样拒收并清空 pending model/migration。
    let dirty_halcyon = ModelInfo {
        default_provider: "halcyon".to_string(),
        default_model: "gpt-5".to_string(),
        available_models: HashSet::new(),
    };
    ar.queue.items.push(halcyon_core::auto_repair::QueueItem {
        thread_id: "t-dirty-halcyon".to_string(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: None,
        target_provider: None,
        target_model: None,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds::model_only(),
        target_cwd: None,
        requires_validation: false,
    });
    assert_eq!(ar.enqueue_unified(&dirty_halcyon, &[]), 0);
    assert_eq!(ar.queue.items.len(), 1);
    assert_eq!(ar.queue.items[0].thread_id, "t-mixed");
    assert!(ar.queue.items[0].kinds.images);
}
