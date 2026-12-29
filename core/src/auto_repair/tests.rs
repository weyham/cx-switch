//! auto_repair 单元测试（自根模块内联 `mod tests` 纯移动，逻辑与夹具不变）。

use super::exec::{
    cwd_resume_skip_reason, dispatch_same_provider_model_repair, explicit_guard_snapshot_matches,
    is_external_codex_running, resolve_effective_model_target, resume_skip_reason,
    run_image_slim_pipeline, sanitize_batch_detail, CwdRepairRunner, ModelRepairStep,
    RepairOutcome,
};
use super::queue::{AutoRepairQueue, QueueItem, QueueStatus, RepairKinds};
use super::{clean_path_string, AutoRepair};
use crate::appserver::AppServerClient;
use crate::rewrite::ModelInfo;
use crate::unified_scan::UnifiedTask;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[test]
fn cwd_runner_falls_back_to_fast_path_when_app_server_missing() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("codex-home");
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let tid = uuid::Uuid::new_v4().to_string();
    let shard = sessions.join(format!("rollout-{tid}.jsonl"));
    let target_dir = dir.path().join("new-cwd");
    std::fs::create_dir_all(&target_dir).unwrap();
    let old_cwd = dir.path().join("gone-cwd");
    let settings = serde_json::json!({
        "model":"m1", "model_provider_id":"openai", "cwd":old_cwd,
        "approval_policy":"never", "approvals_reviewer":"user",
        "permission_profile":{"type":"disabled"},
        "collaboration_mode":{"mode":"default","settings":{"model":"m1"}}
    });
    let body = format!(
        "{}\n{}\n",
        serde_json::json!({"type":"session_meta","ordinal":1,"timestamp":"2026-01-01T00:00:00Z","payload":{"id":tid,"model_provider":"openai","cwd":old_cwd}}),
        serde_json::json!({"type":"event_msg","ordinal":2,"timestamp":"2026-01-01T00:00:01Z","payload":{"type":"thread_settings_applied","thread_id":tid,"thread_settings":settings}})
    );
    std::fs::write(&shard, body.as_bytes()).unwrap();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, model_provider TEXT,
            model TEXT, cwd TEXT, reasoning_effort TEXT, project_id TEXT, thread_source TEXT, archived INTEGER);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?1, ?2, 'openai', 'm1', ?3, 'low', NULL, 'user', 0)",
        rusqlite::params![tid, shard.to_str().unwrap(), old_cwd.to_str().unwrap()],
    )
    .unwrap();
    drop(db);

    let pid = std::sync::atomic::AtomicU32::new(0);
    let mut client = None;
    let mut client_provider = None;
    let mut spawn_error = None;
    let mut batch_snapshot = None;
    let mut snapshot_attempted = false;
    let mut runner = CwdRepairRunner {
        codex_home: &home,
        codex_exe: None,
        work_cwd: dir.path(),
        client: &mut client,
        client_provider: &mut client_provider,
        spawn_error: &mut spawn_error,
        active_child_pid: &pid,
        batch_snapshot: &mut batch_snapshot,
        snapshot_attempted: &mut snapshot_attempted,
    };
    let step = runner.dispatch(&tid, &target_dir, &|| true);
    assert!(
        matches!(step, ModelRepairStep::Done(_)),
        "app-server 不可用时必须回退快路径"
    );
    let content = String::from_utf8(std::fs::read(&shard).unwrap()).unwrap();
    assert!(content.starts_with(&body), "历史前缀逐字节不变");
    assert_eq!(
        crate::model_repair::thread_cwd(&sessions, &tid).as_deref(),
        Some(target_dir.as_path())
    );

    // 目标目录不存在时拒绝修改且文件不变。
    let before_bad = std::fs::read(&shard).unwrap();
    let step_bad = runner.dispatch(&tid, &dir.path().join("missing-target"), &|| true);
    assert!(matches!(
        step_bad,
        ModelRepairStep::Failed(_) | ModelRepairStep::Skipped(_)
    ));
    assert_eq!(std::fs::read(&shard).unwrap(), before_bad);
}

#[test]
fn manual_enqueue_executes_when_codex_exits_and_logs_history() {
    let dir = tempfile::tempdir().unwrap();
    let codex_home = dir.path().join("codex");
    std::fs::create_dir_all(codex_home.join("sessions")).unwrap();

    let mut ar = AutoRepair::load(dir.path());
    let info = ModelInfo {
        default_model: "same".to_string(),
        default_provider: "openai".to_string(),
        available_models: HashSet::from(["same".to_string()]),
    };
    let task = UnifiedTask {
        thread_id: "manual-roots-task".to_string(),
        title: Some("手动任务".to_string()),
        project: Some("demo".to_string()),
        project_source: None,
        parent_thread_id: None,
        cwd_exists: None,
        model_mismatch: None,
        provider_mismatch: None,
        provider_issue_kind: None,
        can_migrate: false,
        archived: false,
        stale_roots: vec![crate::roots_repair::StaleRoot {
            path: "/missing/dir".to_string(),
            action: crate::roots_repair::RootAction::Remove,
        }],
        lineage_breaks: vec![],
        oversized_images: 0,
    };
    assert_eq!(ar.enqueue_unified(&info, &[task]), 1);
    assert!(!ar.queue.items[0].automatic);
    ar.save();

    let mut progressed = 0usize;
    let counts = ar.execute_with_probe(
        None,
        dir.path(),
        &codex_home,
        &mut |_, _, _, _, _| progressed += 1,
        |_| false,
    );
    assert_eq!(counts.done, 1);
    assert_eq!(counts.failed, 0);
    assert_eq!(counts.skipped, 0);
    assert_eq!(progressed, 1);
    assert!(ar.queue.items.is_empty());

    let history = AutoRepair::load_history(dir.path());
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].thread_id, "manual-roots-task");
    assert_eq!(history[0].outcome, "done");
}

#[test]
fn same_provider_model_repair_prefers_app_server_without_calling_fast_path() {
    let mut fast_called = false;
    let step = dispatch_same_provider_model_repair(
        "gpt-new",
        || Ok(Ok(())),
        || {
            fast_called = true;
            Ok(crate::migration::FastRepairOutcome::Done(vec![
                "fast".into()
            ]))
        },
        || true,
        || false,
    );
    assert!(!fast_called);
    assert_eq!(
        step,
        ModelRepairStep::Done(vec![
            "模型：已切换为 gpt-new（路径：app-server）".to_string()
        ])
    );
}

#[test]
fn same_provider_model_repair_never_falls_back_on_app_server_rejection() {
    let cases = [
        (
            "thread already has an active writer".to_string(),
            ModelRepairStep::RetryLater,
        ),
        (
            "cannot change this thread's model provider".to_string(),
            ModelRepairStep::Skipped("模型：提供商不一致，需要单独迁移。未切换模型".to_string()),
        ),
        (
            "rpc rejected".to_string(),
            ModelRepairStep::Failed("模型修复失败: rpc rejected".to_string()),
        ),
    ];
    for (err, expected) in cases {
        let mut fast_called = false;
        let step = dispatch_same_provider_model_repair(
            "gpt-new",
            || Ok(Err(err.clone())),
            || {
                fast_called = true;
                Ok(crate::migration::FastRepairOutcome::Done(vec![
                    "fast".into()
                ]))
            },
            || true,
            || false,
        );
        assert!(!fast_called, "must not fall back on server error: {err}");
        assert_eq!(step, expected);
    }
}

#[test]
fn v2_subagent_non_resumable_rejection_skips_and_preserves_original() {
    for msg in [
        "cannot resume an unloaded multi-agent v2 sub-agent through its parent; resume the parent first",
        "direct app-server input is not allowed for multi-agent v2 sub-agents",
    ] {
        assert!(resume_skip_reason(msg).is_some(), "必须识别不可续跑原因: {msg}");
        let mut fast_called = false;
        let step = dispatch_same_provider_model_repair(
            "target-model",
            || Ok(Err(msg.to_string())),
            || {
                fast_called = true;
                Ok(crate::migration::FastRepairOutcome::Done(vec!["fast".into()]))
            },
            || true,
            || false,
        );
        assert!(!fast_called, "遇到 Codex v2 不可续跑拒绝时不得快路径写入原任务");
        assert!(
            matches!(step, ModelRepairStep::Skipped(ref reason) if reason.contains("Codex v2 子代理不支持独立恢复续跑") && reason.contains("已保留原任务")),
            "必须跳过并给出不可续跑原因，实际：{step:?}"
        );
    }
}

#[test]
fn same_provider_model_repair_falls_back_to_fast_path_when_app_server_unavailable() {
    let step_done = dispatch_same_provider_model_repair(
        "gpt-new",
        || Err("找不到 Codex app-server".to_string()),
        || {
            Ok(crate::migration::FastRepairOutcome::Done(vec![
                "模型：已切换为 gpt-new（路径：fast）".to_string(),
            ]))
        },
        || true,
        || false,
    );
    assert_eq!(
        step_done,
        ModelRepairStep::Done(vec![
            "模型：app-server 不可用，已回退本地快路径（原因：找不到 Codex app-server）"
                .to_string(),
            "模型：已切换为 gpt-new（路径：fast）".to_string(),
        ])
    );

    let step_fb = dispatch_same_provider_model_repair(
        "gpt-new",
        || Err("找不到 Codex app-server".to_string()),
        || {
            Ok(crate::migration::FastRepairOutcome::Fallback(
                "分片格式不支持".to_string(),
            ))
        },
        || true,
        || false,
    );
    assert_eq!(
        step_fb,
        ModelRepairStep::Failed(
            "模型修复失败：app-server 不可用（找不到 Codex app-server），快路径回退（分片格式不支持）"
                .to_string()
        )
    );
}

#[test]
fn enqueue_provider_change_allows_same_provider_model_switch_and_skips_identical() {
    let dir = tempfile::tempdir().unwrap();
    let codex_home = dir.path().join("codex");
    let sessions = crate::codex_paths::sessions_dir(&codex_home);
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        codex_home.join("config.toml"),
        "model_provider = \"halcyon\"\nmodel = \"hcy-demo/m1\"\n\n[model_providers.halcyon]\nname = \"Codex Switch\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
    )
    .unwrap();

    let id_switch = "019a0000-0000-7000-8000-000000000101";
    let id_same = "019a0000-0000-7000-8000-000000000102";
    // 即使包含复杂检查点，同提供商换模型也应允许入队（走官方 app-server）。
    let complex_rollout = sessions.join(format!("rollout-2026-01-01T00-00-01-{id_switch}.jsonl"));
    std::fs::write(
        &complex_rollout,
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "session_meta",
                "payload": { "id": id_switch, "cwd": ws.to_string_lossy(), "model_provider": "halcyon" }
            }),
            serde_json::json!({
                "type": "compacted",
                "payload": { "message": "", "retained_context": { "k": 1 } }
            })
        ),
    )
    .unwrap();
    let same_rollout = sessions.join(format!("rollout-2026-01-01T00-00-02-{id_same}.jsonl"));
    std::fs::write(
        &same_rollout,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "session_meta",
                "payload": { "id": id_same, "cwd": ws.to_string_lossy(), "model_provider": "halcyon" }
            })
        ),
    )
    .unwrap();

    let db = rusqlite::Connection::open(codex_home.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY,
            rollout_path TEXT,
            model_provider TEXT,
            model TEXT,
            cwd TEXT,
            reasoning_effort TEXT,
            project_id TEXT,
            thread_source TEXT,
            archived INTEGER,
            created_at INTEGER,
            updated_at INTEGER,
            title TEXT,
            name TEXT
        );",
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?1, ?2, 'halcyon', 'hcy-demo/m1', ?3, 'medium', NULL, 'user', 0, 1, 1, 't1', 't1')",
        rusqlite::params![id_switch, complex_rollout.to_string_lossy(), ws.to_string_lossy()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?1, ?2, 'halcyon', 'hcy-demo/m2', ?3, 'medium', NULL, 'user', 0, 1, 1, 't2', 't2')",
        rusqlite::params![id_same, same_rollout.to_string_lossy(), ws.to_string_lossy()],
    )
    .unwrap();

    let mut ar = AutoRepair::load(dir.path());
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "gpt-5".to_string();
    let report = ar
        .enqueue_provider_change(
            &codex_home,
            &[id_switch.to_string(), id_same.to_string()],
            "halcyon",
            "hcy-demo/m2",
        )
        .unwrap();
    assert_eq!(report.enqueued, 1);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].thread_id, id_same);
    assert_eq!(report.skipped[0].reason, "已是目标提供商和模型，无需更改");

    let item = ar
        .queue
        .items
        .iter()
        .find(|i| i.thread_id == id_switch)
        .unwrap();
    assert!(item.kinds.model);
    assert!(!item.kinds.migration);
    assert_eq!(item.migration_from, None);
    assert_eq!(item.target_provider.as_deref(), Some("halcyon"));
    assert_eq!(item.target_model.as_deref(), Some("hcy-demo/m2"));

    // resolve_effective_model_target 优先返回显式目标，不受全局 target_model 影响。
    let (eff_p, eff_m, is_explicit) = resolve_effective_model_target(item, &ar.queue);
    assert!(is_explicit);
    assert_eq!(eff_p, "halcyon");
    assert_eq!(eff_m, "hcy-demo/m2");

    // 顶部兼容性清理不得误清显式目标项。
    assert!(!ar.has_pending_non_explicit_migration());
    ar.queue.target_provider = "halcyon".to_string();
    ar.queue.target_model = "incompatible-model".to_string();
    ar.clear_pending_model_and_migration();
    assert_eq!(ar.queue.items.len(), 1);

    // 重复入队同一显式模型变更应被跳过。
    let dup = ar
        .enqueue_provider_change(
            &codex_home,
            &[id_switch.to_string()],
            "halcyon",
            "hcy-demo/m2",
        )
        .unwrap();
    assert_eq!(dup.enqueued, 0);
    assert_eq!(dup.skipped[0].reason, "已在待执行队列中");

    // 改为另一模型应原地替换。
    let repl = ar
        .enqueue_provider_change(
            &codex_home,
            &[id_switch.to_string()],
            "halcyon",
            "hcy-demo/m3",
        )
        .unwrap();
    assert_eq!(repl.enqueued, 1);
    assert_eq!(ar.queue.items.len(), 1);
    assert_eq!(
        ar.queue.items[0].target_model.as_deref(),
        Some("hcy-demo/m3")
    );
}

#[test]
fn explicit_same_provider_model_target_dispatches_to_app_server_independently_of_global_queue() {
    let mut queue = AutoRepairQueue {
        target_provider: "openai".to_string(),
        target_model: "gpt-global".to_string(),
        retry_after_ms: 0,
        items: vec![QueueItem {
            thread_id: "t-explicit".to_string(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: Some("halcyon".to_string()),
            target_model: Some("hcy-demo/m2".to_string()),
            target_cwd: None,
            requires_validation: false,
            automatic: false,
            retry_after_ms: 0,
            kinds: RepairKinds::model_only(),
        }],
        image_slim_selections: Default::default(),
    };
    let (eff_p, eff_m, is_explicit) = resolve_effective_model_target(&queue.items[0], &queue);
    assert!(is_explicit);
    assert_eq!(eff_p, "halcyon");
    assert_eq!(eff_m, "hcy-demo/m2");
    let mut fast_called = false;
    let step = dispatch_same_provider_model_repair(
        &eff_m,
        || Ok(Ok(())),
        || {
            fast_called = true;
            Ok(crate::migration::FastRepairOutcome::Done(vec![]))
        },
        || true,
        || false,
    );
    assert!(!fast_called);
    assert_eq!(
        step,
        ModelRepairStep::Done(vec![
            "模型：已切换为 hcy-demo/m2（路径：app-server）".to_string()
        ])
    );
    // 确认队列全局目标未被改动。
    queue.items[0].status = QueueStatus::Done;
    assert_eq!(queue.target_model, "gpt-global");
}

#[test]
fn execute_with_probe_summary_collects_counts_and_sanitized_details() {
    for (input, expected) in [
        (r"备份 C:\secret\path\rollout-1.bak", "备份 rollout-1.bak"),
        ("备份 /tmp/secret/path/rollout-2.bak", "备份 rollout-2.bak"),
        (
            r"备份 \\nas-share\team\private\rollout-3.bak",
            "备份 rollout-3.bak",
        ),
        (
            r"备份 C:\dir/sub\secret\rollout-4.bak",
            "备份 rollout-4.bak",
        ),
        ("备份 /mnt/c/dir\\sub/rollout-5.bak", "备份 rollout-5.bak"),
        ("备份 C:\\dir\\", "备份已创建"),
        ("备份 /tmp/dir/", "备份已创建"),
        ("备份 /", "备份已创建"),
        ("备份 \\", "备份已创建"),
        ("备份 rollout-plain.bak", "备份 rollout-plain.bak"),
    ] {
        let out = sanitize_batch_detail(input);
        assert_eq!(out, expected, "备份路径脱敏跨平台一致性: {input}");
        assert!(
            !out.contains("secret") && !out.contains("private") && !out.contains("path"),
            "脱敏结果不得残留任何目录段: {out}"
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let codex_home = dir.path().join("codex");
    std::fs::create_dir_all(codex_home.join("sessions")).unwrap();

    let mut ar = AutoRepair::load(dir.path());
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "gpt-5".to_string();
    ar.queue.items = vec![
        QueueItem {
            thread_id: "t-done".to_string(),
            title: Some("正常目录修复".to_string()),
            project: Some("demo".to_string()),
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: None,
            target_model: None,
            target_cwd: None,
            requires_validation: false,
            automatic: false,
            retry_after_ms: 0,
            kinds: RepairKinds {
                model: false,
                migration: false,
                cwd: false,
                roots: true,
                lineage: false,
                images: false,
            },
        },
        QueueItem {
            thread_id: "t-fail".to_string(),
            title: Some("模型不兼容".to_string()),
            project: Some("demo".to_string()),
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: Some("openai".to_string()),
            target_model: Some("hcy-bad/model".to_string()),
            target_cwd: None,
            requires_validation: false,
            automatic: false,
            retry_after_ms: 0,
            kinds: RepairKinds::model_only(),
        },
    ];

    let summary = ar.execute_with_probe_summary(
        None,
        dir.path(),
        &codex_home,
        &mut |_, _, _, _, _| {},
        |_| false,
    );
    assert_eq!(summary.done, 1);
    assert_eq!(summary.failed, 1);
    assert_eq!(summary.skipped, 0);
    assert_eq!(summary.remaining, 0);
    assert!(!summary.paused);
    assert_eq!(summary.items.len(), 2);
    assert_eq!(summary.items[0].thread_id, "t-done");
    assert_eq!(summary.items[0].outcome, RepairOutcome::Done);
    assert!(!summary.items[0].details.is_empty());
    assert_eq!(summary.items[1].thread_id, "t-fail");
    assert_eq!(summary.items[1].outcome, RepairOutcome::Failed);
    assert!(summary.items[1]
        .details
        .iter()
        .any(|d| d.contains("不兼容")));
}

#[test]
fn explicit_target_and_non_coexistence_between_global_and_explicit_items() {
    let mk = |tp: Option<&str>, tm: Option<&str>| QueueItem {
        thread_id: "t1".to_string(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: None,
        target_provider: tp.map(str::to_string),
        target_model: tm.map(str::to_string),
        target_cwd: None,
        requires_validation: false,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds::model_only(),
    };
    assert_eq!(mk(None, None).explicit_target(), None);
    assert_eq!(mk(Some("halcyon"), None).explicit_target(), None);
    assert_eq!(mk(Some("halcyon"), Some("   ")).explicit_target(), None);
    assert_eq!(
        mk(Some(" halcyon "), Some(" hcy-demo/m1 ")).explicit_target(),
        Some(("halcyon", "hcy-demo/m1"))
    );

    let dir = tempfile::tempdir().unwrap();
    let codex_home = dir.path().join("codex");
    let sessions = crate::codex_paths::sessions_dir(&codex_home);
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(
        codex_home.join("config.toml"),
        "model_provider = \"halcyon\"\nmodel = \"hcy-demo/m1\"\n\n[model_providers.halcyon]\nname = \"Codex Switch\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
    )
    .unwrap();
    let tid = "019a0000-0000-7000-8000-000000000201";
    let rollout = sessions.join(format!("rollout-2026-01-01T00-00-01-{tid}.jsonl"));
    std::fs::write(
        &rollout,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "session_meta",
                "payload": { "id": tid, "cwd": ws.to_string_lossy(), "model_provider": "halcyon" }
            })
        ),
    )
    .unwrap();
    let db = rusqlite::Connection::open(codex_home.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, rollout_path TEXT, model_provider TEXT, model TEXT,
            cwd TEXT, reasoning_effort TEXT, project_id TEXT, thread_source TEXT,
            archived INTEGER, created_at INTEGER, updated_at INTEGER, title TEXT, name TEXT
        );",
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?1, ?2, 'halcyon', 'hcy-demo/m1', ?3, 'medium', NULL, 'user', 0, 1, 1, 't1', 't1')",
        rusqlite::params![tid, rollout.to_string_lossy(), ws.to_string_lossy()],
    )
    .unwrap();

    let mut ar = AutoRepair::load(dir.path());
    ar.queue.target_provider = "halcyon".to_string();
    ar.queue.target_model = "hcy-demo/m1".to_string();
    // 先放一个同 thread_id 的全局目标项
    ar.queue.items.push(QueueItem {
        thread_id: tid.to_string(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: None,
        target_provider: None,
        target_model: None,
        target_cwd: None,
        requires_validation: false,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds::model_only(),
    });
    // enqueue_provider_change 应替换掉旧全局项，只保留 1 条显式项。
    let report = ar
        .enqueue_provider_change(&codex_home, &[tid.to_string()], "halcyon", "hcy-demo/m2")
        .unwrap();
    assert_eq!(report.enqueued, 1);
    assert_eq!(ar.queue.items.len(), 1);
    assert_eq!(
        ar.queue.items[0].explicit_target(),
        Some(("halcyon", "hcy-demo/m2"))
    );

    // enqueue_unified 不得剥离、合并或与显式项共存。
    let info = ModelInfo {
        default_provider: "openai".to_string(),
        default_model: "gpt-5".to_string(),
        available_models: HashSet::from(["gpt-5".to_string()]),
    };
    let touched = ar.enqueue_unified(
        &info,
        &[UnifiedTask {
            thread_id: tid.to_string(),
            title: None,
            project: None,
            project_source: None,
            parent_thread_id: None,
            cwd_exists: None,
            model_mismatch: Some("hcy-demo/m1".to_string()),
            provider_mismatch: Some("halcyon".to_string()),
            provider_issue_kind: None,
            can_migrate: true,
            archived: false,
            stale_roots: vec![crate::roots_repair::StaleRoot {
                path: "/missing".to_string(),
                action: crate::roots_repair::RootAction::Remove,
            }],
            lineage_breaks: vec![],
            oversized_images: 2,
        }],
    );
    assert_eq!(touched, 0);
    assert_eq!(ar.queue.items.len(), 1);
    assert_eq!(
        ar.queue.items[0].explicit_target(),
        Some(("halcyon", "hcy-demo/m2"))
    );
    assert!(ar.queue.items[0].kinds.model);
    assert!(!ar.queue.items[0].kinds.roots);
}

#[test]
fn dynamic_child_pid_exclusion_updates_across_guards() {
    let active_pid = std::sync::atomic::AtomicU32::new(0);
    let seen = std::cell::RefCell::new(Vec::<Vec<u32>>::new());
    let probe = |exclude: &[u32]| {
        seen.borrow_mut().push(exclude.to_vec());
        false
    };
    let guard = || is_external_codex_running(&active_pid, &probe);
    assert!(!guard());
    active_pid.store(4242, std::sync::atomic::Ordering::Release);
    assert!(!guard());
    assert_eq!(*seen.borrow(), vec![vec![], vec![4242]]);
}

#[test]
fn enqueue_image_slim_validates_plain_images_archived_and_explicit_targets() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let sessions = crate::codex_paths::sessions_dir(home);
    let archived = crate::codex_paths::archived_sessions_dir(home);
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&archived).unwrap();

    let big = "I".repeat(70 * 1024);
    let make_img_rollout = |path: &Path, tid: &str, count: usize| {
        let mut lines = vec![format!(
            r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}"}}}}"#
        )];
        for i in 0..count {
            lines.push(format!(
                r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"response_item","payload":{{"type":"function_call_output","call_id":"c{i}","output":[{{"type":"input_image","image_url":"data:image/png;base64,{big}"}}]}}}}"#
            ));
        }
        std::fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
    };

    let id_ok = "019e0000-0000-7000-8000-000000000001";
    let id_small = "019e0000-0000-7000-8000-000000000002";
    let id_archived = "019e0000-0000-7000-8000-000000000003";
    let id_explicit = "019e0000-0000-7000-8000-000000000004";
    make_img_rollout(
        &sessions.join(format!("rollout-2026-09-21T00-00-01-{id_ok}.jsonl")),
        id_ok,
        6,
    );
    make_img_rollout(
        &sessions.join(format!("rollout-2026-09-21T00-00-02-{id_small}.jsonl")),
        id_small,
        3,
    );
    make_img_rollout(
        &archived.join(format!("rollout-2026-09-21T00-00-03-{id_archived}.jsonl")),
        id_archived,
        6,
    );
    make_img_rollout(
        &sessions.join(format!("rollout-2026-09-21T00-00-04-{id_explicit}.jsonl")),
        id_explicit,
        6,
    );

    let mut ar = AutoRepair::load(home);
    ar.queue.items.push(QueueItem {
        thread_id: id_explicit.to_string(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: None,
        target_provider: Some("halcyon".to_string()),
        target_model: Some("hcy-demo/m1".to_string()),
        target_cwd: None,
        requires_validation: false,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds::model_only(),
    });

    let report = ar
        .enqueue_image_slim(
            home,
            &[
                id_ok.to_string(),
                id_small.to_string(),
                id_archived.to_string(),
                id_explicit.to_string(),
                "missing-id".to_string(),
            ],
        )
        .unwrap();
    assert_eq!(report.enqueued, 1);
    assert_eq!(report.skipped.len(), 4);
    assert!(ar
        .queue
        .items
        .iter()
        .any(|i| i.thread_id == id_ok && i.kinds.images && !i.kinds.model && !i.kinds.migration));
    assert!(ar
        .queue
        .items
        .iter()
        .any(|i| i.thread_id == id_explicit && !i.kinds.images && i.explicit_target().is_some()));

    // 重复入队同一任务应被跳过。
    let dup = ar.enqueue_image_slim(home, &[id_ok.to_string()]).unwrap();
    assert_eq!(dup.enqueued, 0);
    assert_eq!(dup.skipped.len(), 1);
}

#[test]
fn image_slim_pipeline_skips_projection_reset_when_no_changes_and_dedups_lineage() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let sessions = crate::codex_paths::sessions_dir(home);
    std::fs::create_dir_all(&sessions).unwrap();

    let tid = "019c0000-0000-7000-8000-000000000303";
    let db_path = home.join("thread_history_1.sqlite");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE thread_items (thread_id TEXT, body TEXT);
         CREATE TABLE thread_turns (thread_id TEXT, turn TEXT);
         CREATE TABLE thread_realtime_items (thread_id TEXT, body TEXT);
         CREATE TABLE thread_history_projection_state (thread_id TEXT, next_rollout_byte_offset INTEGER);",
    )
    .unwrap();
    conn.execute("INSERT INTO thread_items VALUES (?1, 'keep')", [tid])
        .unwrap();
    drop(conn);

    // 1) 无需瘦身（0 张超限图）→ 不创建投影备份、不清投影行
    let shard = sessions.join(format!("rollout-2026-09-21T00-00-00-{tid}.jsonl"));
    std::fs::write(
        &shard,
        format!(
            "{}\n",
            serde_json::json!({"type": "session_meta", "payload": {"id": tid}})
        ),
    )
    .unwrap();
    let mut details = Vec::new();
    let mut errors = Vec::new();
    run_image_slim_pipeline(home, tid, true, &mut details, &mut errors, "", None);
    assert!(errors.is_empty());
    let proj_backups_0 = std::fs::read_dir(home)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".bak-projection-"))
        .count();
    assert_eq!(proj_backups_0, 0, "slimmed == 0 且无血缘改动时不得重置投影");

    // 2) 超过 5 张大图 + 子分片 + 同时开启 lineage 校验 → 仅做 1 次投影重置，且血缘回填不重复报错/回填
    let big = "Z".repeat(70 * 1024);
    let mut lines = vec![format!(
        r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}"}}}}"#
    )];
    for i in 0..7 {
        lines.push(format!(
            r#"{{"timestamp":"2026-09-21T00:00:00Z","ordinal":{},"type":"response_item","payload":{{"type":"function_call_output","call_id":"c{i}","output":[{{"type":"input_image","image_url":"data:image/png;base64,{big}"}}]}}}}"#,
            i + 1
        ));
    }
    let content = format!("{}\n", lines.join("\n"));
    std::fs::write(&shard, &content).unwrap();
    let child = sessions.join(format!("rollout-2026-09-21T00-00-00-{tid}_c1.jsonl"));
    std::fs::write(
        &child,
        format!(
            r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}","history_base":{{"thread_id":"{tid}","end_ordinal_exclusive":8,"end_byte_offset":{}}}}}}}"#,
            content.len()
        ) + "\n",
    )
    .unwrap();

    details.clear();
    errors.clear();
    run_image_slim_pipeline(home, tid, true, &mut details, &mut errors, "", None);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    let proj_backups_1 = std::fs::read_dir(home)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".bak-projection-"))
        .count();
    assert_eq!(proj_backups_1, 1, "应仅重置一次投影库");
    assert_eq!(
        details
            .iter()
            .filter(|d| d.starts_with("血缘回填 "))
            .count(),
        1,
        "血缘回填只应记录一次"
    );
}

struct ModelProviderFixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    data_dir: PathBuf,
    work: PathBuf,
    tid: String,
    shard: PathBuf,
}

fn setup_model_provider_fixture(
    global_provider: &str,
    global_model: &str,
    catalog_slugs: &[&str],
    task_provider: &str,
    task_model: &str,
) -> ModelProviderFixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("codex");
    let data_dir = dir.path().join("data");
    let work = dir.path().join("ws");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let catalog: Vec<serde_json::Value> = catalog_slugs
        .iter()
        .map(|s| serde_json::json!({ "slug": s }))
        .collect();
    std::fs::write(
        home.join("catalog.json"),
        serde_json::json!({ "models": catalog }).to_string(),
    )
    .unwrap();
    let hcy_catalog: Vec<serde_json::Value> = catalog_slugs
        .iter()
        .filter(|s| s.starts_with("hcy-"))
        .map(|s| serde_json::json!({ "slug": s }))
        .collect();
    std::fs::write(
        home.join(crate::codex_integration::HALCYON_CATALOG_FILENAME),
        serde_json::json!({ "models": hcy_catalog }).to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "model_provider = \"{global_provider}\"\nmodel = \"{global_model}\"\nmodel_catalog_json = \"catalog.json\"\nmodel_reasoning_effort = \"low\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n"
        ),
    )
    .unwrap();
    let tid = uuid::Uuid::new_v4().to_string();
    let shard = home
        .join("sessions")
        .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
    let settings = serde_json::json!({
        "model": task_model, "model_provider_id": task_provider, "cwd": work,
        "reasoning_effort": "low",
        "approval_policy": "never", "approvals_reviewer": "user",
        "permission_profile": {"type": "disabled"},
        "collaboration_mode": {"mode": "default", "settings": {"model": task_model, "reasoning_effort": "low"}}
    });
    let lines = [
        serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
            "payload": {"id": tid, "session_id": tid, "model_provider": task_provider, "cwd": work, "timestamp": "2026-01-01T00:00:00Z", "source": "vscode", "thread_source": "user"}
        }),
        serde_json::json!({
            "timestamp": "2026-01-01T00:00:02Z", "ordinal": 2, "type": "event_msg",
            "payload": {"type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings}
        }),
    ];
    let body: String = lines
        .iter()
        .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
        .collect();
    std::fs::write(&shard, body).unwrap();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, title TEXT, name TEXT, project_id TEXT, cwd TEXT,
            model_provider TEXT, model TEXT, reasoning_effort TEXT, thread_source TEXT,
            archived INTEGER, created_at INTEGER, updated_at INTEGER, rollout_path TEXT,
            source TEXT, attached_thread_parent_id TEXT
        );",
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads (id, title, cwd, model_provider, model, reasoning_effort, thread_source, archived, created_at, updated_at, rollout_path, source) VALUES (?1, 't', ?2, ?3, ?4, 'low', 'user', 0, 1, 2, ?5, 'vscode')",
        rusqlite::params![
            tid,
            work.to_string_lossy().as_ref(),
            task_provider,
            task_model,
            shard.to_string_lossy().as_ref()
        ],
    )
    .unwrap();
    drop(db);
    ModelProviderFixture {
        _dir: dir,
        home,
        data_dir,
        work,
        tid,
        shard,
    }
}

fn fixture_db_model(f: &ModelProviderFixture) -> (String, String) {
    let db = rusqlite::Connection::open(f.home.join("state_5.sqlite")).unwrap();
    db.query_row(
        "SELECT model_provider, model FROM threads WHERE id = ?1",
        [&f.tid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

fn queue_model_item(ar: &mut AutoRepair, tid: &str, explicit: Option<(&str, &str)>) {
    ar.queue.items.push(QueueItem {
        thread_id: tid.to_string(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: None,
        target_provider: explicit.map(|(p, _)| p.to_string()),
        target_model: explicit.map(|(_, m)| m.to_string()),
        target_cwd: None,
        requires_validation: false,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds::model_only(),
    });
}

#[test]
fn non_explicit_model_repair_uses_task_provider_not_global_openai_provider() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "hcy-kimi/k3.2-flash".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(summary.done, 1, "summary={summary:?}");
    assert_eq!(summary.failed, 0, "summary={summary:?}");
    assert_eq!(
        fixture_db_model(&f),
        ("halcyon".to_string(), "hcy-kimi/k3.2-flash".to_string())
    );
    let authority =
        crate::model_repair::read_thread_authority(&f.shard, &f.tid).expect("authority");
    assert_eq!(authority.provider.as_deref(), Some("halcyon"));
    assert_eq!(authority.model.as_deref(), Some("hcy-kimi/k3.2-flash"));
    assert!(!crate::migration::has_pending_migration(&f.home));
}

#[test]
fn non_explicit_model_repair_not_aborted_by_global_provider_model_mismatch() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "hcy-kimi2/k3.1-pro-highspeed",
        &[
            "hcy-kimi/k3.2-flash",
            "hcy-kimi2/k3.1-pro-highspeed",
            "gpt-5",
        ],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "halcyon".to_string();
    ar.queue.target_model = "hcy-kimi/k3.2-flash".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert!(!summary.paused, "不应中止非显式模型队列: {summary:?}");
    assert_eq!(summary.done, 1, "summary={summary:?}");
    assert_eq!(
        fixture_db_model(&f),
        ("halcyon".to_string(), "hcy-kimi/k3.2-flash".to_string())
    );
}

#[test]
fn explicit_same_provider_model_repair_keeps_halcyon_under_both_global_configs() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for (gp, gm) in [
        ("openai", "gpt-5"),
        ("openai", "hcy-kimi2/k3.1-pro-highspeed"),
    ] {
        let f = setup_model_provider_fixture(
            gp,
            gm,
            &["hcy-kimi/k3.2-flash", "gpt-5"],
            "halcyon",
            "hcy-kimi2/k3.2-flash",
        );
        let prefix = std::fs::read(&f.shard).unwrap();
        let mut ar = AutoRepair::load(&f.data_dir);
        queue_model_item(&mut ar, &f.tid, Some(("halcyon", "hcy-kimi/k3.2-flash")));
        let summary =
            ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| {
                false
            });
        assert_eq!(summary.done, 1, "gp={gp} gm={gm} summary={summary:?}");
        assert_eq!(
            fixture_db_model(&f),
            ("halcyon".to_string(), "hcy-kimi/k3.2-flash".to_string())
        );
        let after = std::fs::read(&f.shard).unwrap();
        assert!(after.starts_with(&prefix), "原始前缀必须逐字节保留");
        assert!(!crate::migration::has_pending_migration(&f.home));
    }
}

#[test]
fn model_only_explicit_cross_provider_does_not_change_provider() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let before = std::fs::read(&f.shard).unwrap();
    let mut ar = AutoRepair::load(&f.data_dir);
    queue_model_item(&mut ar, &f.tid, Some(("openai", "gpt-5")));
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(summary.done, 0);
    assert_eq!(summary.failed, 0);
    assert_eq!(
        summary.skipped, 1,
        "跨 provider 的 model-only 项必须跳过: {summary:?}"
    );
    assert_eq!(
        fixture_db_model(&f),
        ("halcyon".to_string(), "hcy-kimi2/k3.2-flash".to_string())
    );
    assert_eq!(std::fs::read(&f.shard).unwrap(), before);
}

#[test]
fn model_only_explicit_incompatible_target_fails_closed() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let before = std::fs::read(&f.shard).unwrap();
    let mut ar = AutoRepair::load(&f.data_dir);
    queue_model_item(&mut ar, &f.tid, Some(("openai", "hcy-kimi/k3.2-flash")));
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(
        summary.failed, 1,
        "显式 provider/model 不兼容必须失败: {summary:?}"
    );
    assert_eq!(
        fixture_db_model(&f),
        ("halcyon".to_string(), "hcy-kimi2/k3.2-flash".to_string())
    );
    assert_eq!(std::fs::read(&f.shard).unwrap(), before);
}

#[test]
fn real_cross_provider_migration_still_switches_to_openai() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.items.push(QueueItem {
        thread_id: f.tid.clone(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: Some("halcyon".to_string()),
        target_provider: Some("openai".to_string()),
        target_model: Some("gpt-5".to_string()),
        target_cwd: None,
        requires_validation: false,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds {
            model: false,
            migration: true,
            cwd: false,
            roots: false,
            lineage: false,
            images: false,
        },
    });
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(summary.done, 1, "真正跨 provider 迁移应成功: {summary:?}");
    assert_eq!(
        fixture_db_model(&f),
        ("openai".to_string(), "gpt-5".to_string())
    );
    assert!(!crate::migration::has_pending_migration(&f.home));
}

#[test]
fn is_model_available_for_task_provider_uses_shared_provider_registry() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::write(
        home.join("config.toml"),
        "model_provider = \"openai\"\nmodel = \"hcy-kimi2/legacy\"\nmodel_catalog_json = \"catalog.json\"\n",
    )
    .unwrap();
    std::fs::write(
        home.join("catalog.json"),
        r#"{"models":[{"slug":"hcy-kimi/k3.2-flash"},{"slug":"gpt-5"}]}"#,
    )
    .unwrap();
    std::fs::write(
        home.join(crate::codex_integration::HALCYON_CATALOG_FILENAME),
        r#"{"models":[{"slug":"hcy-kimi/k3.2-flash"}]}"#,
    )
    .unwrap();
    std::fs::write(
        home.join("models_cache.json"),
        r#"{"models":[{"slug":"hcy-cached/m1"},{"slug":"gpt-5-codex"}]}"#,
    )
    .unwrap();

    let info = ModelInfo::load(home).unwrap();
    let reg = crate::model_repair::load_provider_registry_status(home, Some(&info), None);
    let ok =
        |m: &str, p: &str| crate::model_repair::is_model_available_for_task_provider(m, p, &reg);
    assert!(ok("hcy-kimi/k3.2-flash", "halcyon"));
    assert!(!ok("gpt-5", "halcyon"), "halcyon 下非 hcy 模型前缀不兼容");
    assert!(
        !ok("hcy-kimi2/legacy", "halcyon"),
        "不兼容全局默认模型不污染 halcyon 目录"
    );
    assert!(ok("gpt-5", "openai"));
    assert!(!ok("hcy-kimi/k3.2-flash", "openai"));

    let live: std::collections::HashSet<String> =
        ["hcy-kimi/k3.2-flash".to_string()].into_iter().collect();
    let reg_live =
        crate::model_repair::load_provider_registry_status(home, Some(&info), Some(&live));
    assert!(
        !crate::model_repair::is_model_available_for_task_provider(
            "hcy-kimi2/legacy",
            "halcyon",
            &reg_live
        ),
        "live 路由覆盖后不再使用缓存残留"
    );
}

#[test]
fn non_explicit_stale_target_model_skips_item_without_touching_task_or_batch() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "halcyon",
        "hcy-kimi2/k3.2-flash",
        &["hcy-kimi/k3.2-flash"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let before = std::fs::read(&f.shard).unwrap();
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "halcyon".to_string();
    ar.queue.target_model = "hcy-kimi2/k3.2-flash".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert!(!summary.paused);
    assert_eq!(summary.done, 0);
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.skipped, 1, "陈旧目标模型必须单项跳过: {summary:?}");
    assert_eq!(
        fixture_db_model(&f),
        ("halcyon".to_string(), "hcy-kimi2/k3.2-flash".to_string())
    );
    assert_eq!(std::fs::read(&f.shard).unwrap(), before);
}

#[test]
#[ignore = "显式运行：需要本机捆绑 codex.exe app-server（隔离临时 CODEX_HOME，不访问真实上游）"]
fn real_appserver_same_provider_model_repair_keeps_halcyon_with_global_openai_mismatch() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(codex_exe) = crate::appserver::default_install_root()
        .and_then(|root| crate::appserver::find_codex_exe(&root))
    else {
        eprintln!("未找到本机捆绑 codex.exe，跳过真实 app-server 合成验收");
        return;
    };
    const DISABLE_ARGS: &[&str] = &[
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

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let req_lines = Arc::new(StdMutex::new(Vec::<String>::new()));
    let req_bg = req_lines.clone();
    let server_thread = std::thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        while !stop_bg.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let mut stream = stream;
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    let mut content_len = 0usize;
                    let mut first = true;
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if first {
                            req_bg.lock().unwrap().push(line.trim().to_string());
                            first = false;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    if content_len > 0 {
                        let mut buf = vec![0u8; content_len];
                        let _ = std::io::Read::read_exact(&mut reader, &mut buf);
                    }
                    let body = r#"{"object":"list","data":[{"id":"hcy-kimi/k3.2-flash","object":"model","created":1,"owned_by":"halcyon"}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("codex-home");
    let work = tmp.path().join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let home_str = clean_path_string(&home);
    {
        let init_client = AppServerClient::spawn_with_args(
            &codex_exe,
            &work,
            &[
                ("CODEX_HOME".to_string(), home_str.clone()),
                ("HOME".to_string(), home_str.clone()),
                (
                    "OPENAI_API_KEY".to_string(),
                    "sk-loopback-dummy".to_string(),
                ),
            ],
            DISABLE_ARGS,
        )
        .expect("启动隔离 app-server 初始化 schema 失败");
        drop(init_client);
    }
    assert!(home.join("state_5.sqlite").is_file());

    let make_task = |model: &str| -> String {
        let tid = uuid::Uuid::new_v4().to_string();
        let shard = home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        std::fs::create_dir_all(shard.parent().unwrap()).unwrap();
        let settings = serde_json::json!({
            "model": model, "model_provider_id": "halcyon", "cwd": work,
            "reasoning_effort": "low",
            "approval_policy": "never", "approvals_reviewer": "user",
            "permission_profile": {"type": "disabled"},
            "collaboration_mode": {"mode": "default", "settings": {"model": model, "reasoning_effort": "low"}}
        });
        let lines = [
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
                "payload": {
                    "id": tid, "session_id": tid, "model_provider": "halcyon", "cwd": work,
                    "timestamp": "2026-01-01T00:00:00Z",
                    "runtime_workspace_roots": [work],
                    "originator": "Codex Desktop", "cli_version": "0.179.0",
                    "source": "vscode", "thread_source": "user", "history_mode": "paginated",
                    "base_instructions": {
                        "text": "You are Codex.",
                        "provenance": { "type": "model", "model": model }
                    }
                }
            }),
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:01Z", "ordinal": 2, "type": "response_item",
                "payload": { "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": "synthetic fixture" }] }
            }),
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:02Z", "ordinal": 3, "type": "event_msg",
                "payload": {
                    "type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings
                }
            }),
        ];
        let body: String = lines
            .iter()
            .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
            .collect();
        std::fs::write(&shard, body).unwrap();

        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        let cols: std::collections::BTreeSet<String> = {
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
                rusqlite::types::Value::from(shard.to_string_lossy().into_owned()),
            ),
            (
                "model_provider",
                rusqlite::types::Value::from("halcyon".to_string()),
            ),
            ("model", rusqlite::types::Value::from(model.to_string())),
            (
                "reasoning_effort",
                rusqlite::types::Value::from("low".to_string()),
            ),
            (
                "cwd",
                rusqlite::types::Value::from(work.to_string_lossy().into_owned()),
            ),
            (
                "title",
                rusqlite::types::Value::from("synthetic".to_string()),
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
        let values: Vec<rusqlite::types::Value> = chosen.into_iter().map(|(_, v)| v).collect();
        db.execute(&sql, rusqlite::params_from_iter(values))
            .unwrap();
        tid
    };

    let probe_tid = make_task("hcy-kimi2/k3.2-flash");
    let explicit_tid = make_task("hcy-kimi2/k3.2-flash");
    let nonexplicit_tid = make_task("hcy-kimi2/k3.2-flash");

    std::fs::write(
        home.join("config.toml"),
        format!(
            "model_provider = \"openai\"\nmodel = \"hcy-kimi2/k3.1-pro-highspeed\"\nmodel_reasoning_effort = \"low\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nwire_api = \"responses\"\nexperimental_bearer_token = \"sk-loopback-dummy\"\n"
        ),
    )
    .unwrap();
    std::fs::write(
        home.join(crate::codex_integration::HALCYON_CATALOG_FILENAME),
        r#"{"models":[{"slug":"hcy-kimi/k3.2-flash"}]}"#,
    )
    .unwrap();

    // 直接验证官方行为：不带 -c 时即使传 modelProvider=halcyon 也报 modelProviderMismatch；
    // 使用 spawn_for_provider（-c model_provider="halcyon"）后 thread/resume 成功且保持 provider。
    {
        let mut plain_client = AppServerClient::spawn_with_args(
            &codex_exe,
            &work,
            &[
                ("CODEX_HOME".to_string(), home_str.clone()),
                ("HOME".to_string(), home_str.clone()),
                (
                    "OPENAI_API_KEY".to_string(),
                    "sk-loopback-dummy".to_string(),
                ),
            ],
            DISABLE_ARGS,
        )
        .expect("启动直接 probe app-server 失败");
        let plain_err = plain_client
            .resume_with_overrides(
                &probe_tid,
                Some("hcy-kimi/k3.2-flash"),
                Some("halcyon"),
                None,
            )
            .expect_err("不带 -c 且全局为 openai 时传 modelProvider 也应被官方拒绝");
        eprintln!("不带 -c 官方报错: {plain_err}");
        assert!(plain_err.contains("This chat uses halcyon"));
        drop(plain_client);

        let mut provider_client = AppServerClient::spawn_for_provider(
            &codex_exe,
            &work,
            &[("CODEX_HOME".to_string(), home_str.clone())],
            "halcyon",
        )
        .expect("spawn_for_provider 启动失败");
        provider_client
            .resume_with_overrides(
                &probe_tid,
                Some("hcy-kimi/k3.2-flash"),
                Some("halcyon"),
                None,
            )
            .expect("显式传任务 provider=halcyon 的官方 thread/resume 必须成功");
        drop(provider_client);
    }

    // 完整队列执行：全局 config.toml 是 openai + hcy-kimi2 遗留错配，且包含非显式 queue.target_provider=openai。
    let data_dir = tmp.path().join("data");
    let mut ar = AutoRepair::load(&data_dir);
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "hcy-kimi/k3.2-flash".to_string();
    queue_model_item(
        &mut ar,
        &explicit_tid,
        Some(("halcyon", "hcy-kimi/k3.2-flash")),
    );
    queue_model_item(&mut ar, &nonexplicit_tid, None);
    crate::appserver::reset_test_spawn_for_provider();
    let summary = ar.execute_with_probe_summary(
        Some(&codex_exe),
        &work,
        &home,
        &mut |_, _, _, _, _| {},
        |_| false,
    );
    stop.store(true, Ordering::SeqCst);
    let _ = server_thread.join();

    assert!(!summary.paused, "不应暂停: {summary:?}");
    assert_eq!(
        summary.done, 2,
        "真实 app-server 路径应两个都完成: {summary:?}"
    );
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.skipped, 0);
    assert_eq!(summary.items.len(), 2);
    assert_eq!(
        crate::appserver::test_spawn_for_provider_args(),
        vec!["halcyon".to_string()],
        "连续两个 halcyon 模型修复项必须复用同一 app-server 进程而非每项重启"
    );
    for entry in &summary.items {
        assert!(
            entry.details.iter().any(|d| d.contains("路径：app-server")),
            "必须真实走 app-server 而非快路径回退: {entry:?}"
        );
    }
    for tid in [&explicit_tid, &nonexplicit_tid] {
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        let (prov, model): (String, String) = db
            .query_row(
                "SELECT model_provider, model FROM threads WHERE id = ?1",
                [tid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(prov, "halcyon");
        assert_eq!(model, "hcy-kimi/k3.2-flash");
        assert!(crate::model_repair::thread_provider_mismatch(
            &home.join("sessions"),
            tid,
            "halcyon",
        )
        .is_none());
    }
    assert!(!crate::migration::has_pending_migration(&home));
    let reqs = req_lines.lock().unwrap();
    assert!(
        !reqs.iter().any(|r| r.contains("/responses")),
        "模型修复 resume 不得向模型上游发送推理请求: {reqs:?}"
    );
    drop(ar);
}

fn merge_test_item(tid: &str, tm: &str, requires_validation: bool) -> QueueItem {
    QueueItem {
        thread_id: tid.to_string(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: None,
        target_provider: Some("halcyon".to_string()),
        target_model: Some(tm.to_string()),
        target_cwd: None,
        requires_validation,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds::model_only(),
    }
}

#[test]
fn batch_remove_only_deletes_matching_snapshot_item() {
    let dir = tempfile::tempdir().unwrap();
    let mut ar = AutoRepair::load(dir.path());
    let orig_a = merge_test_item("t-a", "m-old", false);
    let orig_b = merge_test_item("t-b", "m-b", false);
    ar.queue.items = vec![orig_a.clone(), orig_b.clone()];
    let original_items = ar.queue.items.clone();

    // 用户在回调获得锁之前取消原项并为同 tid 重新入队新目标。
    let re_a = merge_test_item("t-a", "m-new", false);
    ar.queue.items.retain(|i| i.thread_id != "t-a");
    ar.queue.items.push(re_a.clone());

    assert!(
        !ar.remove_batch_item(&original_items, "t-a"),
        "同 tid 的新入队项不能被原批次结算回调删除"
    );
    assert_eq!(ar.queue.items, vec![orig_b.clone(), re_a]);

    assert!(ar.remove_batch_item(&original_items, "t-b"));
    assert_eq!(ar.queue.items.len(), 1);
    assert_eq!(ar.queue.items[0].thread_id, "t-a");
}

#[test]
fn batch_merge_preserves_concurrent_mutations_and_updates_untouched_pending() {
    let dir = tempfile::tempdir().unwrap();
    let mut ar = AutoRepair::load(dir.path());
    let orig_b = merge_test_item("t-b", "m-b", false);
    let orig_cancel = merge_test_item("t-cancel", "m-c", false);
    let mut orig_mod = merge_test_item("t-mod", "m-mod-old", false);
    orig_mod.kinds.images = true;
    let orig_val = merge_test_item("t-val", "m-val", true);
    ar.queue.items = vec![
        orig_b.clone(),
        orig_cancel.clone(),
        orig_mod.clone(),
        orig_val.clone(),
    ];
    ar.queue.image_slim_selections.insert(
        "t-mod".to_string(),
        crate::image_slim::ImageSlimSelection {
            source_fingerprint: "fp-old".to_string(),
            slim_image_ids: vec!["i1".to_string()],
        },
    );
    let original_items = ar.queue.items.clone();

    // worker 剩余状态：只保留未完成的 Pending 项；t-b 未被用户改动但 retry_after_ms 被 worker 推迟。
    let mut worker_queue = ar.queue.clone();
    worker_queue.target_model = "stale-worker-target".to_string();
    let mut w_b = orig_b.clone();
    w_b.retry_after_ms = 7777;
    worker_queue.items = vec![w_b, orig_cancel.clone(), orig_mod.clone(), orig_val.clone()];
    worker_queue.image_slim_selections.insert(
        "t-gone".to_string(),
        crate::image_slim::ImageSlimSelection {
            source_fingerprint: "fp-stale".to_string(),
            slim_image_ids: vec!["i9".to_string()],
        },
    );

    // 执行期间用户在共享队列上的并发改动：
    ar.queue.items.retain(|i| i.thread_id != "t-cancel");
    let mut modified_mod = merge_test_item("t-mod", "m-mod-user", false);
    modified_mod.kinds.images = true;
    for item in &mut ar.queue.items {
        if item.thread_id == "t-mod" {
            *item = modified_mod.clone();
        }
    }
    let added = merge_test_item("t-new", "m-new", false);
    ar.queue.items.push(added.clone());
    ar.queue.target_model = "user-target".to_string();
    ar.queue.retry_after_ms = 4444;
    ar.queue.image_slim_selections.insert(
        "t-mod".to_string(),
        crate::image_slim::ImageSlimSelection {
            source_fingerprint: "fp-user".to_string(),
            slim_image_ids: vec!["i2".to_string(), "i3".to_string()],
        },
    );

    ar.merge_batch_result(&original_items, &worker_queue);

    let by_tid = |tid: &str| ar.queue.items.iter().find(|i| i.thread_id == tid);
    assert_eq!(by_tid("t-b").map(|i| i.retry_after_ms), Some(7777));
    assert!(
        by_tid("t-cancel").is_none(),
        "用户已取消项不得被 worker 复活"
    );
    assert_eq!(
        by_tid("t-mod"),
        Some(&modified_mod),
        "用户改过的目标不被 worker 覆盖"
    );
    assert_eq!(by_tid("t-new"), Some(&added), "并发新增项不得丢失");
    assert_eq!(by_tid("t-val").map(|i| i.requires_validation), Some(true));
    assert_eq!(ar.queue.target_model, "user-target");
    assert_eq!(ar.queue.retry_after_ms, 4444);
    assert_eq!(
        ar.queue.image_slim_selections["t-mod"].source_fingerprint, "fp-user",
        "执行期间的图片选择修改不得被覆盖"
    );
    assert!(
        !ar.queue.image_slim_selections.contains_key("t-gone"),
        "已不存在的 pending 图片项的残留选择必须被清理"
    );
}

#[test]
fn batch_merge_persists_consistent_queue_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let mut ar = AutoRepair::load(dir.path());
    ar.queue.target_model = "m0".to_string();
    ar.queue.items = vec![merge_test_item("t-1", "m1", false)];
    ar.save();
    let original_items = ar.queue.items.clone();
    let worker_queue = ar.queue.clone();

    ar.queue.items.push(merge_test_item("t-2", "m2", false));
    ar.queue.target_model = "m-user".to_string();
    ar.merge_batch_result(&original_items, &worker_queue);
    ar.save();

    let loaded = AutoRepair::load(dir.path());
    assert_eq!(loaded.queue.items, ar.queue.items);
    assert_eq!(loaded.queue.target_model, ar.queue.target_model);
    assert_eq!(loaded.queue.target_provider, ar.queue.target_provider);
    assert_eq!(loaded.queue.items.len(), 2);
    assert_eq!(loaded.queue.target_model, "m-user");
}

#[test]
fn batch_execution_concurrent_changes_not_lost_resurrected_or_overwritten_on_disk() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let b_tid = uuid::Uuid::new_v4().to_string();
    let b_shard = f
        .home
        .join("sessions")
        .join(format!("rollout-2026-01-01T00-00-00-{b_tid}.jsonl"));
    let settings = serde_json::json!({
        "model": "hcy-kimi2/k3.2-flash", "model_provider_id": "halcyon", "cwd": f.work,
        "reasoning_effort": "low",
        "approval_policy": "never", "approvals_reviewer": "user",
        "permission_profile": {"type": "disabled"},
        "collaboration_mode": {"mode": "default", "settings": {"model": "hcy-kimi2/k3.2-flash", "reasoning_effort": "low"}}
    });
    let b_lines = [
        serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
            "payload": {"id": b_tid, "session_id": b_tid, "model_provider": "halcyon", "cwd": f.work, "timestamp": "2026-01-01T00:00:00Z", "source": "vscode", "thread_source": "user"}
        }),
        serde_json::json!({
            "timestamp": "2026-01-01T00:00:02Z", "ordinal": 2, "type": "event_msg",
            "payload": {"type": "thread_settings_applied", "thread_id": b_tid, "thread_settings": settings}
        }),
    ];
    let b_body: String = b_lines
        .iter()
        .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
        .collect();
    std::fs::write(&b_shard, b_body).unwrap();
    let db = rusqlite::Connection::open(f.home.join("state_5.sqlite")).unwrap();
    db.execute(
        "INSERT INTO threads (id, title, cwd, model_provider, model, reasoning_effort, thread_source, archived, created_at, updated_at, rollout_path, source) VALUES (?1, 'b', ?2, 'halcyon', 'hcy-kimi2/k3.2-flash', 'low', 'user', 0, 1, 2, ?3, 'vscode')",
        rusqlite::params![b_tid, f.work.to_string_lossy(), b_shard.to_string_lossy()],
    )
    .unwrap();
    drop(db);

    let mut worker = AutoRepair::load(&f.data_dir);
    queue_model_item(
        &mut worker,
        &f.tid,
        Some(("halcyon", "hcy-kimi/k3.2-flash")),
    );
    queue_model_item(
        &mut worker,
        &b_tid,
        Some(("halcyon", "hcy-kimi/k3.2-flash")),
    );
    worker.save();
    let mut live = AutoRepair::load(&f.data_dir);
    let original_items = worker.queue.items.clone();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_in_cb = stop.clone();
    let a_tid = f.tid.clone();
    let b_tid_cb = b_tid.clone();
    let re_a = merge_test_item(&a_tid, "hcy-kimi/re-enqueued", false);
    let re_a_cb = re_a.clone();
    let c_tid = uuid::Uuid::new_v4().to_string();
    let c_item = merge_test_item(&c_tid, "hcy-kimi/concurrent-new", true);
    let c_cb = c_item.clone();
    let mut remove_tid_seen = None;

    let summary = worker.execute_with_probe_summary(
        None,
        &f.work,
        &f.home,
        &mut |_, _, tid, _, _| {
            if tid == a_tid {
                // 用户并发操作先于回调获取锁发生：取消旧 A 与 B、同 tid 重新入队 A、新增 C、改队列目标。
                live.queue
                    .items
                    .retain(|i| i.thread_id != a_tid && i.thread_id != b_tid_cb);
                live.queue.items.push(re_a_cb.clone());
                live.queue.items.push(c_cb.clone());
                live.queue.target_model = "user-queue-target".to_string();
                stop_in_cb.store(true, Ordering::SeqCst);
                live.remove_batch_item(&original_items, tid);
                remove_tid_seen = Some(tid.to_string());
            }
        },
        move |_| stop.load(Ordering::SeqCst),
    );

    assert_eq!(summary.done, 1, "第一项 A 必须真实完成: {summary:?}");
    assert!(summary.paused, "stop 后 B 不得继续执行: {summary:?}");
    assert_eq!(remove_tid_seen.as_deref(), Some(a_tid.as_str()));
    assert_eq!(
        fixture_db_model(&f),
        ("halcyon".to_string(), "hcy-kimi/k3.2-flash".to_string())
    );

    live.merge_batch_result(&original_items, &worker.queue);
    live.save();
    let persisted = AutoRepair::load(&f.data_dir);

    for q in [&live.queue, &persisted.queue] {
        assert!(
            q.items.iter().any(|i| i.thread_id == a_tid && i == &re_a),
            "结算后同 tid 新入队项不得被删除或覆盖: {:?}",
            q.items
        );
        assert!(q.items.iter().any(|i| i == &c_item), "并发新增项不得丢失");
        assert!(
            q.items.iter().all(|i| i.thread_id != b_tid),
            "执行期间被取消且未处理的 B 不得被复活"
        );
        assert_eq!(q.target_model, "user-queue-target");
    }
    assert_eq!(persisted.queue.items, live.queue.items);

    let db = rusqlite::Connection::open(f.home.join("state_5.sqlite")).unwrap();
    let b_model: String = db
        .query_row("SELECT model FROM threads WHERE id = ?1", [&b_tid], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        b_model, "hcy-kimi2/k3.2-flash",
        "B 的原始任务模型不应被改动"
    );
    drop(db);
}

#[test]
#[ignore = "显式运行：需要本机捆绑 codex.exe app-server（隔离临时 CODEX_HOME，不访问真实上游）"]
fn real_appserver_cwd_repair_keeps_task_provider_model_effort_across_providers() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(codex_exe) = crate::appserver::default_install_root()
        .and_then(|root| crate::appserver::find_codex_exe(&root))
    else {
        eprintln!("未找到本机捆绑 codex.exe，跳过");
        return;
    };
    const DISABLE_ARGS: &[&str] = &[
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
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("codex-home");
    let old_cwd = tmp.path().join("old-cwd");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&old_cwd).unwrap();
    let home_str = clean_path_string(&home);
    {
        let init = AppServerClient::spawn_with_args(
            &codex_exe,
            &old_cwd,
            &[
                ("CODEX_HOME".to_string(), home_str.clone()),
                ("HOME".to_string(), home_str.clone()),
                (
                    "OPENAI_API_KEY".to_string(),
                    "sk-loopback-dummy".to_string(),
                ),
            ],
            DISABLE_ARGS,
        )
        .expect("初始化隔离 state_5 schema 失败");
        drop(init);
    }
    std::fs::write(
        home.join("config.toml"),
        "model_provider = \"openai\"\nmodel = \"gpt-5\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:9/v1\"\nwire_api = \"responses\"\nexperimental_bearer_token = \"sk-loopback-dummy\"\n\n[model_providers.relay_x]\nname = \"Relay\"\nbase_url = \"http://127.0.0.1:9/v1\"\nwire_api = \"responses\"\nexperimental_bearer_token = \"sk-loopback-dummy\"\n",
    )
    .unwrap();

    let specs = [
        ("halcyon", "hcy-kimi/k3.2-flash", "medium"),
        ("halcyon", "hcy-kimi/k3.2-flash", "low"),
        ("relay_x", "m-x", "medium"),
    ];
    let mut expected = Vec::new();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    for (idx, (prov, model, effort)) in specs.iter().enumerate() {
        let tid = uuid::Uuid::new_v4().to_string();
        let target_dir = tmp.path().join(format!("target-{idx}"));
        std::fs::create_dir_all(&target_dir).unwrap();
        let shard = home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        std::fs::create_dir_all(shard.parent().unwrap()).unwrap();
        let settings = serde_json::json!({
            "model": model, "model_provider_id": prov, "cwd": old_cwd,
            "reasoning_effort": effort,
            "approval_policy": "never", "approvals_reviewer": "user",
            "permission_profile": {"type": "disabled"},
            "collaboration_mode": {"mode": "default", "settings": {"model": model, "reasoning_effort": effort}}
        });
        let lines = [
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
                "payload": {
                    "id": tid, "session_id": tid, "model_provider": prov, "cwd": old_cwd,
                    "timestamp": "2026-01-01T00:00:00Z", "runtime_workspace_roots": [old_cwd],
                    "originator": "Codex Desktop", "cli_version": "0.179.0",
                    "source": "vscode", "thread_source": "user", "history_mode": "paginated",
                    "base_instructions": { "text": "You are Codex.", "provenance": { "type": "model", "model": model } }
                }
            }),
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:01Z", "ordinal": 2, "type": "response_item",
                "payload": { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "synthetic" }] }
            }),
            serde_json::json!({
                "timestamp": "2026-01-01T00:00:02Z", "ordinal": 3, "type": "event_msg",
                "payload": { "type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings }
            }),
        ];
        let body: String = lines
            .iter()
            .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
            .collect();
        std::fs::write(&shard, body).unwrap();
        let cols: std::collections::BTreeSet<String> = {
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
                rusqlite::types::Value::from(shard.to_string_lossy().into_owned()),
            ),
            (
                "model_provider",
                rusqlite::types::Value::from(prov.to_string()),
            ),
            ("model", rusqlite::types::Value::from(model.to_string())),
            (
                "reasoning_effort",
                rusqlite::types::Value::from(effort.to_string()),
            ),
            (
                "cwd",
                rusqlite::types::Value::from(old_cwd.to_string_lossy().into_owned()),
            ),
            (
                "title",
                rusqlite::types::Value::from("cwd-test".to_string()),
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
        let values: Vec<rusqlite::types::Value> = chosen.into_iter().map(|(_, v)| v).collect();
        db.execute(&sql, rusqlite::params_from_iter(values))
            .unwrap();
        expected.push((
            tid,
            prov.to_string(),
            model.to_string(),
            effort.to_string(),
            target_dir,
        ));
    }
    drop(db);

    // 直接驱动 runner 验证 client 复用策略：同 provider 连续项复用进程，切 provider 重建。
    {
        let mut client: Option<AppServerClient> = None;
        let mut client_provider: Option<String> = None;
        let mut spawn_error: Option<String> = None;
        let mut batch_snapshot = None;
        let mut snapshot_attempted = false;
        let pid_atomic = std::sync::atomic::AtomicU32::new(0);
        let mut runner = CwdRepairRunner {
            codex_home: &home,
            codex_exe: Some(&codex_exe),
            work_cwd: &old_cwd,
            client: &mut client,
            client_provider: &mut client_provider,
            spawn_error: &mut spawn_error,
            active_child_pid: &pid_atomic,
            batch_snapshot: &mut batch_snapshot,
            snapshot_attempted: &mut snapshot_attempted,
        };
        let mut pids = Vec::new();
        for (idx, (tid, _, _, _, target_dir)) in expected.iter().enumerate() {
            let tdir = tmp.path().join(format!("direct-target-{idx}"));
            std::fs::create_dir_all(&tdir).unwrap();
            let _ = target_dir;
            let step = runner.dispatch(tid, &tdir, &|| true);
            assert!(matches!(step, ModelRepairStep::Done(_)), "{step:?}");
            pids.push(runner.client.as_ref().map(|c| c.pid()).unwrap_or(0));
        }
        assert_ne!(pids[0], 0);
        assert_eq!(
            pids[0], pids[1],
            "连续同 provider 的 CWD 项应复用同一 app-server"
        );
        assert_ne!(
            pids[1], pids[2],
            "provider 变化时必须重建 app-server client"
        );
    }

    let mut ar = AutoRepair::load(&tmp.path().join("data"));
    for (tid, _, _, _, target_dir) in &expected {
        ar.queue.items.push(QueueItem {
            thread_id: tid.clone(),
            title: None,
            project: None,
            status: QueueStatus::Pending,
            migration_from: None,
            target_provider: None,
            target_model: None,
            target_cwd: Some(target_dir.to_string_lossy().into_owned()),
            requires_validation: false,
            automatic: false,
            retry_after_ms: 0,
            kinds: RepairKinds {
                model: false,
                migration: false,
                cwd: true,
                roots: false,
                lineage: false,
                images: false,
            },
        });
    }
    let summary = ar.execute_with_probe_summary(
        Some(&codex_exe),
        &old_cwd,
        &home,
        &mut |_, _, _, _, _| {},
        |_| false,
    );
    assert_eq!(
        summary.done, 3,
        "3 个跨 provider CWD 修复应全部完成: {summary:?}"
    );
    assert_eq!(summary.failed, 0, "{summary:?}");
    assert_eq!(
        summary.skipped, 0,
        "不应因全局 openai 而跳过 CWD 修复: {summary:?}"
    );
    for entry in &summary.items {
        assert!(
            entry.details.iter().any(|d| d.contains("路径：app-server")),
            "CWD 修复必须走官方 app-server 路径: {entry:?}"
        );
    }
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    for (tid, prov, model, effort, target_dir) in &expected {
        let (ap, am, ae, acwd): (String, String, String, String) = db
            .query_row(
                "SELECT model_provider, model, reasoning_effort, cwd FROM threads WHERE id = ?1",
                [tid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(&ap, prov, "provider 不得改变");
        assert_eq!(&am, model, "model 不得改变");
        assert_eq!(&ae, effort, "effort 不得改变");
        assert_eq!(
            PathBuf::from(&acwd).canonicalize().ok(),
            target_dir.canonicalize().ok(),
            "DB cwd 必须更新为目标目录"
        );
        assert!(
            crate::model_repair::thread_provider_mismatch(&home.join("sessions"), tid, prov,)
                .is_none(),
            "分片权威 provider 不得改变"
        );
    }
    drop(db);
    assert!(!crate::migration::has_pending_migration(&home));
}

#[test]
fn cwd_resume_skip_reason_does_not_reuse_model_provider_wording() {
    assert_eq!(
        cwd_resume_skip_reason("This chat uses halcyon, but your current provider is openai"),
        None
    );
    assert_eq!(
        cwd_resume_skip_reason("cannot change this thread's model provider"),
        None
    );
    assert!(
        cwd_resume_skip_reason("cannot resume an unloaded multi-agent v2 sub-agent")
            .is_some_and(|s| !s.contains("模型"))
    );
    assert_eq!(
        cwd_resume_skip_reason("no rollout found"),
        Some("找不到任务历史文件")
    );
}

#[test]
fn s3_perf_execute_batch_current_ownership_avoids_full_inventory_scan_file() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let mut ar = AutoRepair::load(&f.data_dir);
    queue_model_item(&mut ar, &f.tid, Some(("halcyon", "hcy-kimi/k3.2-flash")));
    crate::repair::reset_test_io_counters();
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(summary.done, 1, "{summary:?}");
    assert_eq!(
        crate::repair::test_io_counters(),
        (0, 0),
        "execute_with_probe_summary 起始的 current_ownership 不得跑全量图片/scan_file 扫描"
    );
}

#[test]
fn h_batch_repair_entry_serializes_actual_settled_item_kinds_camel_case() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let t2 = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-kimi2/k3.2-flash");
    let k1 = RepairKinds {
        model: true,
        migration: false,
        cwd: false,
        roots: false,
        lineage: false,
        images: false,
    };
    let k2 = RepairKinds {
        model: false,
        migration: false,
        cwd: false,
        roots: true,
        lineage: true,
        images: false,
    };
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "halcyon".to_string();
    ar.queue.target_model = "hcy-kimi/k3.2-flash".to_string();
    queue_model_item(&mut ar, &f.tid, Some(("halcyon", "hcy-kimi/k3.2-flash")));
    ar.queue.items.last_mut().unwrap().kinds = k1;
    queue_model_item(&mut ar, &t2, None);
    ar.queue.items.last_mut().unwrap().kinds = k2;

    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(
        summary.items.len(),
        2,
        "两个实际结算项都应有记录: {summary:?}"
    );
    let v = serde_json::to_value(&summary).unwrap();
    let arr = v["items"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    for (tid, expected_kinds) in [(f.tid.as_str(), k1), (t2.as_str(), k2)] {
        let entry = arr
            .iter()
            .find(|e| e["threadId"] == tid)
            .expect("summary.items 必须按实际结算项保留 threadId");
        assert!(entry["outcome"].is_string(), "outcome 仍为原有字符串契约");
        assert!(entry["details"].is_array(), "details 字段保持不变");
        let ks = &entry["kinds"];
        assert!(ks.is_object(), "每个结算项必须携带自身 kinds 对象: {entry}");
        for key in ["model", "migration", "cwd", "roots", "lineage", "images"] {
            assert!(
                ks[key].is_boolean(),
                "kinds.{key} 应为 camelCase 布尔字段: {ks}"
            );
        }
        assert_eq!(ks["model"], expected_kinds.model);
        assert_eq!(ks["migration"], expected_kinds.migration);
        assert_eq!(ks["cwd"], expected_kinds.cwd);
        assert_eq!(ks["roots"], expected_kinds.roots);
        assert_eq!(ks["lineage"], expected_kinds.lineage);
        assert_eq!(ks["images"], expected_kinds.images);
    }
}

#[test]
fn p1a_non_explicit_openai_target_from_custom_default_is_skipped() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 顾问探针：原任务 openai/hcy-removed/old，全局已登记 relay/relay-only，
    // models_cache 只有 gpt-5，非显式目标 relay/relay-only（执行模型值 relay-only 与任务 provider=openai 前缀兼容）。
    let f = setup_model_provider_fixture(
        "relay",
        "relay-only",
        &["gpt-5"],
        "openai",
        "hcy-removed/old",
    );
    let mut cfg = std::fs::read_to_string(f.home.join("config.toml")).unwrap();
    cfg.push_str(
        "\n[model_providers.relay]\nname = \"Relay\"\nbase_url = \"https://relay.invalid/v1\"\n",
    );
    std::fs::write(f.home.join("config.toml"), cfg).unwrap();
    std::fs::write(
        f.home.join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-5"}]}"#,
    )
    .unwrap();

    let before_shard = std::fs::read(&f.shard).unwrap();
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "relay".to_string();
    ar.queue.target_model = "relay-only".to_string();
    queue_model_item(&mut ar, &f.tid, None);

    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert!(!summary.paused, "单项跳过不应中止批次: {summary:?}");
    assert_eq!(
        summary.done, 0,
        "无 openai 正证据的 relay-only 不得写入: {summary:?}"
    );
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.skipped, 1, "应单项 skipped: {summary:?}");
    assert_eq!(
        fixture_db_model(&f),
        ("openai".to_string(), "hcy-removed/old".to_string()),
        "DB 模型不得被改成无证据目标"
    );
    assert_eq!(
        std::fs::read(&f.shard).unwrap(),
        before_shard,
        "rollout 不得被修改"
    );
}

#[test]
fn p1a_non_explicit_custom_and_empty_catalog_fail_closed_with_positive_control() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    // 非默认已注册 provider `other`：models_by_provider 无条目时不得回退“未知即可写”。
    let f = setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "other", "old-m");
    let mut cfg = std::fs::read_to_string(f.home.join("config.toml")).unwrap();
    cfg.push_str(
        "\n[model_providers.other]\nname = \"Other\"\nbase_url = \"https://other.invalid/v1\"\n",
    );
    std::fs::write(f.home.join("config.toml"), cfg).unwrap();
    std::fs::write(
        f.home.join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-5"}]}"#,
    )
    .unwrap();
    let before_shard = std::fs::read(&f.shard).unwrap();
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "target-not-in-catalog".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(
        summary.done, 0,
        "other provider 无正证据目标不得执行: {summary:?}"
    );
    assert_eq!(summary.skipped, 1);
    assert_eq!(
        fixture_db_model(&f),
        ("other".to_string(), "old-m".to_string())
    );
    assert_eq!(std::fs::read(&f.shard).unwrap(), before_shard);

    // 非 halcyon 完全无目录证据（含全局 openai 默认 hcy 遗留错配导致 openai 集合为空）→ fail closed。
    let f2 = setup_model_provider_fixture("openai", "hcy-kimi2/legacy", &[], "openai", "gpt-old");
    let mut ar2 = AutoRepair::load(&f2.data_dir);
    ar2.queue.target_provider = "openai".to_string();
    ar2.queue.target_model = "gpt-unlisted".to_string();
    queue_model_item(&mut ar2, &f2.tid, None);
    let summary2 =
        ar2.execute_with_probe_summary(None, &f2.work, &f2.home, &mut |_, _, _, _, _| {}, |_| {
            false
        });
    assert_eq!(
        summary2.done, 0,
        "空目录非 halcyon 执行必须 fail closed: {summary2:?}"
    );
    assert_eq!(summary2.skipped, 1);
    assert_eq!(
        fixture_db_model(&f2),
        ("openai".to_string(), "gpt-old".to_string())
    );

    // 正向对照：models_cache 提供 openai 目标正证据时，非显式 openai 模型修复照常成功。
    std::fs::write(
        f2.home.join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-5"}]}"#,
    )
    .unwrap();
    let mut ar3 = AutoRepair::load(&f2.data_dir);
    ar3.queue.target_provider = "openai".to_string();
    ar3.queue.target_model = "gpt-5".to_string();
    queue_model_item(&mut ar3, &f2.tid, None);
    let summary3 =
        ar3.execute_with_probe_summary(None, &f2.work, &f2.home, &mut |_, _, _, _, _| {}, |_| {
            false
        });
    assert_eq!(summary3.done, 1, "有正证据的目标应正常执行: {summary3:?}");
    assert_eq!(
        fixture_db_model(&f2),
        ("openai".to_string(), "gpt-5".to_string())
    );
}

fn fixture_db_model_for_tid(f: &ModelProviderFixture, tid: &str) -> (String, String) {
    let db = rusqlite::Connection::open(f.home.join("state_5.sqlite")).unwrap();
    db.query_row(
        "SELECT model_provider, model FROM threads WHERE id = ?1",
        [tid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

fn compile_stdio_mock_app_server_with_home(_codex_home: &Path, build_dir: &Path) -> PathBuf {
    let src = r##"use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

fn str_field(line: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let start = line.find(&pat)? + pat.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn num_field(line: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\":");
    let start = line.find(&pat)? + pat.len();
    let digits: String = line[start..].chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn append(path: &PathBuf, text: &str) {
    if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{text}");
        let _ = f.flush();
    }
}

fn main() {
    let home = PathBuf::from(std::env::var("CODEX_HOME").unwrap_or_default());
    let events = home.join("mock-events.txt");
    append(&events, &format!("start:{}", std::process::id()));
    let stdin = io::stdin();
    let mut out = io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() { continue; }
        let method = str_field(&line, "method").unwrap_or_default();
        match method.as_str() {
            "initialize" => {
                let id = num_field(&line, "id").unwrap_or(1);
                let _ = writeln!(out, "{{\"id\":{id},\"result\":{{\"userAgent\":\"mock\"}}}}");
                let _ = out.flush();
            }
            "initialized" => {}
            "thread/resume" => {
                append(&events, &format!("resume:{}", str_field(&line, "threadId").unwrap_or_default()));
                let mode = fs::read_to_string(home.join("mock-mode.txt")).unwrap_or_default();
                let mode = mode.trim().to_string();
                let id = num_field(&line, "id").unwrap_or(1);
                if mode == "exit_after_one" {
                    let tid = str_field(&line, "threadId").unwrap_or_default();
                    let model = str_field(&line, "model").unwrap_or_default();
                    let prov = str_field(&line, "modelProvider").unwrap_or_default();
                    let _ = writeln!(out, "{{\"id\":{id},\"result\":{{\"thread\":{{\"id\":\"{tid}\"}},\"model\":\"{model}\",\"modelProvider\":\"{prov}\"}}}}");
                    let _ = out.flush();
                    std::process::exit(0);
                }
                if mode == "reject_first_overall" {
                    let log = fs::read_to_string(&events).unwrap_or_default();
                    let resumes = log.lines().filter(|l| l.starts_with("resume:")).count();
                    if resumes == 1 {
                        let _ = writeln!(out, "{{\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"mock rpc transient failure\"}}}}");
                        let _ = out.flush();
                        continue;
                    }
                }
                let tid = str_field(&line, "threadId").unwrap_or_default();
                let model = str_field(&line, "model").unwrap_or_default();
                let prov = str_field(&line, "modelProvider").unwrap_or_default();
                let _ = writeln!(out, "{{\"id\":{id},\"result\":{{\"thread\":{{\"id\":\"{tid}\"}},\"model\":\"{model}\",\"modelProvider\":\"{prov}\"}}}}");
                let _ = out.flush();
            }
            _ => {
                if let Some(id) = num_field(&line, "id") {
                    let _ = writeln!(out, "{{\"id\":{id},\"result\":{{}}}}");
                    let _ = out.flush();
                }
            }
        }
    }
}
"##;
    let src_path = build_dir.join("mock_stdio_as.rs");
    std::fs::write(&src_path, src).unwrap();
    let exe_path = build_dir.join(format!("mock-codex-as{}", std::env::consts::EXE_SUFFIX));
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
fn p1g_reuses_dead_appserver_respawns_for_next_item() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    // mock 模式文件写在 codex_home，供子进程读取。
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    std::fs::write(f.home.join("mock-mode.txt"), b"exit_after_one").unwrap();
    let exe = compile_stdio_mock_app_server_with_home(&f.home, dir.path());

    let t2 = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-kimi2/k3.2-flash");
    let mut ar = AutoRepair::load(&f.data_dir);
    queue_model_item(&mut ar, &f.tid, Some(("halcyon", "hcy-kimi/k3.2-flash")));
    queue_model_item(&mut ar, &t2, Some(("halcyon", "hcy-kimi/k3.2-flash")));

    crate::appserver::reset_test_spawn_for_provider();
    let summary = ar.execute_with_probe_summary(
        Some(&exe),
        &f.work,
        &f.home,
        &mut |_, _, _, _, _| {},
        |_| false,
    );
    assert_eq!(
        summary.done, 2,
        "mock 每次响应一次 resume 后退出：基线应 done=2（每项重建子进程），不得复用死进程: {summary:?}"
    );
    assert_eq!(summary.failed, 0, "不应出现 failed: {summary:?}");
    assert_eq!(summary.skipped, 0);
    let events = std::fs::read_to_string(f.home.join("mock-events.txt")).unwrap();
    let starts = events.lines().filter(|l| l.starts_with("start:")).count();
    let resumes = events.lines().filter(|l| l.starts_with("resume:")).count();
    assert_eq!(starts, 2, "两个任务各 spawn 一个新子进程: {events}");
    assert_eq!(resumes, 2, "每个任务恰好一次官方 resume: {events}");
}

#[test]
fn p1g_resume_error_releases_client_without_blind_retry_of_current_item() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    std::fs::write(f.home.join("mock-mode.txt"), b"reject_first_overall").unwrap();
    let exe = compile_stdio_mock_app_server_with_home(&f.home, dir.path());

    let t2 = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-kimi2/k3.2-flash");
    let mut ar = AutoRepair::load(&f.data_dir);
    queue_model_item(&mut ar, &f.tid, Some(("halcyon", "hcy-kimi/k3.2-flash")));
    queue_model_item(&mut ar, &t2, Some(("halcyon", "hcy-kimi/k3.2-flash")));

    let summary = ar.execute_with_probe_summary(
        Some(&exe),
        &f.work,
        &f.home,
        &mut |_, _, _, _, _| {},
        |_| false,
    );
    assert_eq!(
        summary.failed, 1,
        "第 1 项官方 RPC 错误如实 failed，本项不盲重试: {summary:?}"
    );
    assert_eq!(
        summary.done, 1,
        "resume 出错后释放 client，第 2 项用新子进程成功 done=1: {summary:?}"
    );
    let events = std::fs::read_to_string(f.home.join("mock-events.txt")).unwrap();
    let starts = events.lines().filter(|l| l.starts_with("start:")).count();
    let resumes = events.lines().filter(|l| l.starts_with("resume:")).count();
    assert_eq!(
        resumes, 2,
        "resume 总次数恰为 2（失败项不重试、下一项执行一次）: {events}"
    );
    assert_eq!(
        starts, 2,
        "第 1 项 resume 出错后 client 已释放，第 2 项新建进程: {events}"
    );
}

#[test]
fn p1g_alive_appserver_still_reused_across_same_provider_items() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    std::fs::write(f.home.join("mock-mode.txt"), b"stay_alive").unwrap();
    let exe = compile_stdio_mock_app_server_with_home(&f.home, dir.path());

    let t2 = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-kimi2/k3.2-flash");
    let mut ar = AutoRepair::load(&f.data_dir);
    queue_model_item(&mut ar, &f.tid, Some(("halcyon", "hcy-kimi/k3.2-flash")));
    queue_model_item(&mut ar, &t2, Some(("halcyon", "hcy-kimi/k3.2-flash")));

    let summary = ar.execute_with_probe_summary(
        Some(&exe),
        &f.work,
        &f.home,
        &mut |_, _, _, _, _| {},
        |_| false,
    );
    assert_eq!(
        summary.done, 2,
        "存活同 provider client 正常复用完成: {summary:?}"
    );
    assert_eq!(summary.failed, 0);
    let events = std::fs::read_to_string(f.home.join("mock-events.txt")).unwrap();
    let starts = events.lines().filter(|l| l.starts_with("start:")).count();
    assert_eq!(
        starts, 1,
        "健康存活时两个同 provider 项复用同一子进程: {events}"
    );
}

#[test]
fn p1b_live_routes_source_rechecked_between_items_and_before_write() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    // 1) 项间 live 路由移除：第 1 项成功后路由中删掉目标模型，第 2 项不得再写。
    let f = setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "halcyon", "hcy-old-1");
    let t2 = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-old-2");
    let live_cell = std::sync::Arc::new(std::sync::Mutex::new(
        ["hcy-live/a".to_string()]
            .into_iter()
            .collect::<HashSet<_>>(),
    ));
    let mut ar = AutoRepair::load(&f.data_dir);
    // 静态快照故意保留旧值，验证执行不依赖批次初静态快照。
    ar.set_halcyon_models(live_cell.lock().unwrap().clone());
    let cell_for_provider = live_cell.clone();
    ar.set_live_halcyon_models_provider(move || cell_for_provider.lock().ok().map(|s| s.clone()));
    ar.queue.target_provider = "halcyon".to_string();
    ar.queue.target_model = "hcy-live/a".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    queue_model_item(&mut ar, &t2, None);

    let mut removed_once = false;
    let summary = ar.execute_with_probe_summary(
        None,
        &f.work,
        &f.home,
        &mut |settled, _, _, _, _| {
            if settled == 1 && !removed_once {
                live_cell
                    .lock()
                    .unwrap()
                    .insert("hcy-live/other".to_string());
                live_cell.lock().unwrap().remove("hcy-live/a");
                removed_once = true;
            }
        },
        |_| false,
    );
    assert!(!summary.paused, "不应中止: {summary:?}");
    assert_eq!(summary.done, 1, "仅第 1 项应完成: {summary:?}");
    assert_eq!(
        summary.skipped, 1,
        "第 2 项目标已不在 live 路由必须跳过: {summary:?}"
    );
    assert_eq!(summary.failed, 0);
    assert_eq!(
        fixture_db_model_for_tid(&f, &t2),
        ("halcyon".to_string(), "hcy-old-2".to_string())
    );

    // 2) 同一项内写前 guard 复核：初始检查仍包含目标，到写前 guard 时 live 路由已移除 → 仍不得写入。
    let f3 =
        setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "halcyon", "hcy-before-guard");
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut ar3 = AutoRepair::load(&f3.data_dir);
    ar3.set_halcyon_models(["hcy-live/g".to_string()].into_iter().collect());
    let calls_for_provider = calls.clone();
    ar3.set_live_halcyon_models_provider(move || {
        let n = calls_for_provider.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            Some(["hcy-live/g".to_string()].into_iter().collect())
        } else {
            Some(HashSet::new())
        }
    });
    ar3.queue.target_provider = "halcyon".to_string();
    ar3.queue.target_model = "hcy-live/g".to_string();
    queue_model_item(&mut ar3, &f3.tid, None);
    let summary3 =
        ar3.execute_with_probe_summary(None, &f3.work, &f3.home, &mut |_, _, _, _, _| {}, |_| {
            false
        });
    assert_eq!(
        summary3.done, 0,
        "写前 guard 发现 live 路由移除必须拦截: {summary3:?}"
    );
    assert_eq!(summary3.skipped, 1, "应跳过未切换: {summary3:?}");
    assert_eq!(
        fixture_db_model(&f3),
        ("halcyon".to_string(), "hcy-before-guard".to_string())
    );
    assert!(
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "写前 guard 必须再次调用动态来源"
    );
}

#[test]
fn p1b_catalog_removed_between_items_blocks_remaining_target() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["gpt-5", "gpt-6"],
        "openai",
        "gpt-old-1",
    );
    let t2 = add_s5_model_task(&f.home, &f.work, "openai", "gpt-old-2");
    std::fs::write(
        f.home.join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-5"},{"slug":"gpt-6"}]}"#,
    )
    .unwrap();
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "gpt-5".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    queue_model_item(&mut ar, &t2, None);

    let mut mutated = false;
    let summary = ar.execute_with_probe_summary(
        None,
        &f.work,
        &f.home,
        &mut |settled, _, _, _, _| {
            if settled == 1 && !mutated {
                std::fs::write(
                    f.home.join("catalog.json"),
                    r#"{"models":[{"slug":"gpt-6"}]}"#,
                )
                .unwrap();
                std::fs::write(
                    f.home.join("models_cache.json"),
                    r#"{"models":[{"slug":"gpt-6"}]}"#,
                )
                .unwrap();
                let cfg = std::fs::read_to_string(f.home.join("config.toml"))
                    .unwrap()
                    .replace("model = \"gpt-5\"", "model = \"gpt-6\"");
                std::fs::write(f.home.join("config.toml"), cfg).unwrap();
                mutated = true;
            }
        },
        |_| false,
    );
    assert_eq!(summary.done, 1, "第 1 项在目录移除前完成: {summary:?}");
    assert_eq!(
        summary.skipped, 1,
        "目录移除 gpt-5 后第 2 项必须跳过: {summary:?}"
    );
    assert_eq!(summary.failed, 0);
    assert_eq!(
        fixture_db_model_for_tid(&f, &t2),
        ("openai".to_string(), "gpt-old-2".to_string())
    );
}

#[test]
fn s2_non_explicit_model_repair_rejects_model_only_in_cache_not_provider_catalog() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    std::fs::write(
        f.home.join("models_cache.json"),
        r#"{"models":[{"slug":"hcy-ghost/stale-cache"}]}"#,
    )
    .unwrap();
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "halcyon".to_string();
    ar.queue.target_model = "hcy-ghost/stale-cache".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(
        summary.done, 0,
        "不在当前任务 provider 模型目录中的缓存残留不得作为非显式目标写入: {summary:?}"
    );
    assert_eq!(
        fixture_db_model(&f),
        ("halcyon".to_string(), "hcy-kimi2/k3.2-flash".to_string()),
        "任务模型不应被改成缓存残留 ghost 模型"
    );
}

#[test]
fn s2_live_halcyon_models_override_stale_disk_catalog_in_both_directions() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi2/removed", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.set_halcyon_models(["hcy-kimi/fresh-only".to_string()].into_iter().collect());
    ar.queue.target_provider = "halcyon".to_string();
    ar.queue.target_model = "hcy-kimi2/removed".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let stale =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(
        stale.done, 0,
        "磁盘目录残留但已不在 live 路由的模型不得执行: {stale:?}"
    );
    assert_eq!(
        fixture_db_model(&f),
        ("halcyon".to_string(), "hcy-kimi2/k3.2-flash".to_string())
    );

    ar.queue.items.clear();
    ar.queue.target_model = "hcy-kimi/fresh-only".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let fresh =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(
        fresh.done, 1,
        "live 路由中的新模型即使未写磁盘目录也应可用: {fresh:?}"
    );
    assert_eq!(
        fixture_db_model(&f),
        ("halcyon".to_string(), "hcy-kimi/fresh-only".to_string())
    );
}

#[test]
fn s5_explicit_migration_guard_uses_cached_registration_check() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.items.push(QueueItem {
        thread_id: f.tid.clone(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: Some("halcyon".to_string()),
        target_provider: Some("openai".to_string()),
        target_model: Some("gpt-5".to_string()),
        target_cwd: None,
        requires_validation: false,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds {
            model: false,
            migration: true,
            cwd: false,
            roots: false,
            lineage: false,
            images: false,
        },
    });
    crate::migration::reset_test_list_registered_calls();
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(summary.done, 1, "显式跨 provider 迁移必须成功: {summary:?}");
    let calls = crate::migration::test_list_registered_calls();
    assert!(
        calls <= 3,
        "显式迁移 guard 不得每次重读解析 config.toml（实测 list_registered_providers 调用 {calls} 次）"
    );
}

#[test]
fn explicit_guard_config_fingerprint_rejects_equal_length_change_and_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cfg = home.join("config.toml");
    let a_bytes = b"[model_providers.aaaa]\nbase_url = \"https://a.invalid/v1\"\n";
    let b_bytes = b"[model_providers.bbbb]\nbase_url = \"https://a.invalid/v1\"\n";
    assert_eq!(
        a_bytes.len(),
        b_bytes.len(),
        "构造等长 A/B 配置确保内容不同但长度相同"
    );

    std::fs::write(&cfg, a_bytes).unwrap();
    let snap_a = crate::migration::explicit_guard_config_snapshot(home, "aaaa").unwrap();
    assert!(snap_a.1, "A 配置下 aaaa 已注册");
    assert!(explicit_guard_snapshot_matches(Some(snap_a), Some(snap_a)));

    std::fs::write(&cfg, b_bytes).unwrap();
    let snap_b = crate::migration::explicit_guard_config_snapshot(home, "aaaa").unwrap();
    assert!(!snap_b.1, "同一字节快照里 B 配置已不含 aaaa");
    assert_ne!(snap_a.0, snap_b.0, "等长不同内容哈希必须不同");
    assert!(!explicit_guard_snapshot_matches(Some(snap_a), Some(snap_b)));

    // 同字节一致性：反复切换等长配置，快照的 registered 标志必须与当下哈希对应同一份内容。
    for _ in 0..64 {
        std::fs::write(&cfg, a_bytes).unwrap();
        let s = crate::migration::explicit_guard_config_snapshot(home, "aaaa").unwrap();
        assert_eq!(s.0, snap_a.0);
        assert!(s.1);
        std::fs::write(&cfg, b_bytes).unwrap();
        let s2 = crate::migration::explicit_guard_config_snapshot(home, "aaaa").unwrap();
        assert_eq!(s2.0, snap_b.0);
        assert!(!s2.1);
    }

    // 起始或当前未注册、哈希不一致、任一读失败/超限均 fail closed。
    assert!(!explicit_guard_snapshot_matches(None, Some(snap_a)));
    assert!(!explicit_guard_snapshot_matches(Some(snap_a), None));
    assert!(!explicit_guard_snapshot_matches(
        Some((snap_a.0, false)),
        Some(snap_a)
    ));
    assert!(!explicit_guard_snapshot_matches(
        Some(snap_a),
        Some((snap_a.0, false))
    ));
    assert!(!explicit_guard_snapshot_matches(
        Some(snap_a),
        Some((snap_b.0, true))
    ));

    std::fs::write(&cfg, b"[[broken toml").unwrap();
    assert!(
        crate::migration::explicit_guard_config_snapshot(home, "aaaa").is_none(),
        "非法 TOML 必须 fail closed 而非回退猜测注册表"
    );
    std::fs::remove_file(&cfg).unwrap();
    assert!(crate::migration::explicit_guard_config_snapshot(home, "aaaa").is_none());
    std::fs::write(
        &cfg,
        vec![b' '; (crate::config::MAX_CONFIG_FILE_BYTES + 1) as usize],
    )
    .unwrap();
    assert!(
        crate::migration::explicit_guard_config_snapshot(home, "aaaa").is_none(),
        "超限 config.toml 不得读取哈希或注册表"
    );
}

#[test]
fn s5_non_explicit_migration_guard_reuses_model_info_cache() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "gpt-5".to_string();
    ar.queue.items.push(QueueItem {
        thread_id: f.tid.clone(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: Some("halcyon".to_string()),
        target_provider: None,
        target_model: None,
        target_cwd: None,
        requires_validation: false,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds {
            model: false,
            migration: true,
            cwd: false,
            roots: false,
            lineage: false,
            images: false,
        },
    });
    crate::rewrite::reset_test_model_info_builds();
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(summary.done, 1, "非显式迁移必须成功: {summary:?}");
    let builds = crate::rewrite::test_model_info_builds();
    assert!(
        builds <= 4,
        "非显式迁移 guard 应命中 ModelInfoCache 而非每次重建（实测 from_settings 调用 {builds} 次）"
    );
}

fn add_s5_model_task(home: &Path, work: &Path, provider: &str, model: &str) -> String {
    let tid = uuid::Uuid::new_v4().to_string();
    let shard = home
        .join("sessions")
        .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
    let settings = serde_json::json!({
        "model": model, "model_provider_id": provider, "cwd": work,
        "reasoning_effort": "low",
        "approval_policy": "never", "approvals_reviewer": "user",
        "permission_profile": {"type": "disabled"},
        "collaboration_mode": {"mode": "default", "settings": {"model": model, "reasoning_effort": "low"}}
    });
    let lines = [
        serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
            "payload": {"id": tid, "session_id": tid, "model_provider": provider, "cwd": work, "timestamp": "2026-01-01T00:00:00Z", "source": "vscode", "thread_source": "user"}
        }),
        serde_json::json!({
            "timestamp": "2026-01-01T00:00:02Z", "ordinal": 2, "type": "event_msg",
            "payload": {"type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings}
        }),
    ];
    let body: String = lines
        .iter()
        .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
        .collect();
    std::fs::write(&shard, body).unwrap();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute(
        "INSERT INTO threads (id, title, cwd, model_provider, model, reasoning_effort, thread_source, archived, created_at, updated_at, rollout_path, source) VALUES (?1, 't', ?2, ?3, ?4, 'low', 'user', 0, 1, 2, ?5, 'vscode')",
        rusqlite::params![
            tid,
            work.to_string_lossy(),
            provider,
            model,
            shard.to_string_lossy()
        ],
    )
    .unwrap();
    drop(db);
    tid
}

#[test]
fn s5_model_repair_app_server_reuses_consecutive_provider_only() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture(
        "openai",
        "gpt-5",
        &["hcy-kimi/k3.2-flash", "gpt-5"],
        "halcyon",
        "hcy-kimi2/k3.2-flash",
    );
    let t2 = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-kimi2/k3.2-flash");
    let t3 = add_s5_model_task(&f.home, &f.work, "openai", "gpt-5-old");
    let t4 = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-kimi2/k3.2-flash");
    let mut ar = AutoRepair::load(&f.data_dir);
    queue_model_item(&mut ar, &f.tid, Some(("halcyon", "hcy-kimi/k3.2-flash")));
    queue_model_item(&mut ar, &t2, Some(("halcyon", "hcy-kimi/k3.2-flash")));
    queue_model_item(&mut ar, &t3, Some(("openai", "gpt-5")));
    queue_model_item(&mut ar, &t4, Some(("halcyon", "hcy-kimi/k3.2-flash")));

    let missing_exe = f.home.join("no-such-codex-exe-9f3a.exe");
    crate::appserver::reset_test_spawn_for_provider();
    let summary = ar.execute_with_probe_summary(
        Some(&missing_exe),
        &f.work,
        &f.home,
        &mut |_, _, _, _, _| {},
        |_| false,
    );
    assert_eq!(
        summary.done, 4,
        "app-server 不可用时应全部走快路径完成: {summary:?}"
    );
    assert!(
        !summary.paused,
        "不得因子进程状态误判外部 Codex 而中止: {summary:?}"
    );
    assert_eq!(
        crate::appserver::test_spawn_for_provider_args(),
        vec![
            "halcyon".to_string(),
            "openai".to_string(),
            "halcyon".to_string()
        ],
        "连续同 provider 项只发起一次 spawn；provider 变化再切回时各重启一次"
    );
}

fn p1i_image_item(tid: &str) -> QueueItem {
    QueueItem {
        thread_id: tid.to_string(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: None,
        target_provider: None,
        target_model: None,
        target_cwd: None,
        requires_validation: false,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds {
            model: false,
            migration: false,
            cwd: false,
            roots: false,
            lineage: false,
            images: true,
        },
    }
}

#[test]
fn p1i_enqueue_image_selection_merges_with_model_and_survives_interrupted_batch() {
    use base64::Engine;

    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "openai", "gpt-4o");

    let img = image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]));
    let mut buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut buf, image::ImageFormat::Png)
        .unwrap();
    let url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(buf.into_inner())
    );
    let mut body = std::fs::read_to_string(&f.shard).unwrap();
    for (ordinal, ts) in [(3, "2026-01-01T00:00:03Z"), (4, "2026-01-01T00:00:04Z")] {
        let line = serde_json::json!({
            "timestamp": ts, "ordinal": ordinal, "type": "response_item",
            "payload": {
                "type": "function_call_output", "call_id": format!("c{ordinal}"),
                "output": [{ "type": "input_image", "image_url": url }]
            }
        });
        body.push_str(&format!("{}\n", line));
    }
    std::fs::write(&f.shard, body).unwrap();

    let mut ar = AutoRepair::load(&f.data_dir);
    let info = ModelInfo {
        default_provider: "openai".to_string(),
        default_model: "gpt-5".to_string(),
        available_models: HashSet::from(["gpt-5".to_string()]),
    };
    let task = UnifiedTask {
        thread_id: f.tid.clone(),
        title: Some("合成任务".to_string()),
        project: None,
        project_source: None,
        parent_thread_id: None,
        cwd_exists: None,
        model_mismatch: Some("gpt-4o".to_string()),
        provider_mismatch: None,
        provider_issue_kind: None,
        can_migrate: false,
        archived: false,
        stale_roots: Vec::new(),
        lineage_breaks: Vec::new(),
        oversized_images: 1,
    };
    assert_eq!(ar.enqueue_unified(&info, &[task]), 1);
    assert_eq!(ar.queue.items.len(), 1);
    assert!(ar.queue.items[0].kinds.model);

    let page = crate::image_slim::list_thread_images(&f.home, &f.tid, None, None).unwrap();
    assert!(page.writable);
    let overrides = vec![crate::image_slim::ImageSlimOverride {
        image_id: page.items[0].image_id.clone(),
        action: crate::image_slim::ImageSlimAction::Slim,
    }];
    let rep = ar
        .enqueue_image_slim_selection(&f.home, &f.tid, &page.source_fingerprint, &overrides)
        .unwrap();
    assert_eq!(rep.enqueued, 1, "图片选择应入队: {rep:?}");
    assert!(
        ar.queue.items.len() == 1
            && ar.queue.items[0].kinds.model
            && ar.queue.items[0].kinds.images,
        "同任务普通模型项与图片选择不得产生无序双项，应安全合并保留两种 kinds: {:?}",
        ar.queue.items
    );
    let expected_sel = crate::image_slim::ImageSlimSelection {
        source_fingerprint: page.source_fingerprint.clone(),
        slim_image_ids: vec![page.items[0].image_id.clone()],
    };
    assert_eq!(
        ar.queue.image_slim_selections.get(&f.tid),
        Some(&expected_sel)
    );

    // 顾问流程：clone worker -> running=true 立即中止 -> merge -> save/reload。
    let mut worker = ar.clone();
    let original_items = worker.queue.items.clone();
    let mut live = ar.clone();
    let summary = {
        let mut cb = |_: usize, _: usize, tid: &str, _: RepairOutcome, _: u64| {
            live.remove_batch_item(&original_items, tid);
        };
        worker.execute_with_probe_summary(None, &f.work, &f.home, &mut cb, |_| true)
    };
    assert!(summary.paused);
    assert_eq!(summary.remaining, 1);
    live.merge_batch_result(&original_items, &worker.queue);
    live.save();
    let reloaded = AutoRepair::load(&f.data_dir);
    for q in [&live.queue, &reloaded.queue] {
        assert_eq!(q.items.len(), 1, "中止合并不应丢项或复制项");
        assert!(q.items[0].kinds.model && q.items[0].kinds.images);
        assert_eq!(q.image_slim_selections.get(&f.tid), Some(&expected_sel));
    }

    // 待副本验收项不可被静默合并图片选择。
    let mut guarded = AutoRepair::load(&f.data_dir);
    guarded.queue.items.clear();
    guarded.queue.image_slim_selections.clear();
    let mut val_item = merge_test_item(&f.tid, "m-val", true);
    val_item.kinds.migration = false;
    val_item.migration_from = None;
    guarded.queue.items.push(val_item.clone());
    let rep2 = guarded
        .enqueue_image_slim_selection(&f.home, &f.tid, &page.source_fingerprint, &overrides)
        .unwrap();
    assert_eq!(rep2.enqueued, 0);
    assert_eq!(guarded.queue.items, vec![val_item]);
    assert!(guarded.queue.image_slim_selections.is_empty());
}

#[test]
fn p1i_legacy_same_tid_two_items_merge_and_remove_by_identity() {
    let dir = tempfile::tempdir().unwrap();
    let tid = uuid::Uuid::new_v4().to_string();
    let item_a = merge_test_item(&tid, "m-a", false);
    let item_b = p1i_image_item(&tid);
    let sel = crate::image_slim::ImageSlimSelection {
        source_fingerprint: "fp-legacy".to_string(),
        slim_image_ids: vec!["img-1".to_string()],
    };
    let mut ar = AutoRepair::load(dir.path());
    ar.queue.items = vec![item_a.clone(), item_b.clone()];
    ar.queue
        .image_slim_selections
        .insert(tid.clone(), sel.clone());
    ar.save();
    let original_items = ar.queue.items.clone();

    // 1) 已落盘双项 [(model), (images)] 在 running=true 中止后按各自身份保留，不退化为两个 model。
    let mut worker = ar.clone();
    let summary = worker.execute_with_probe_summary(
        None,
        dir.path(),
        &dir.path().join("codex"),
        &mut |_, _, _, _, _| {},
        |_| true,
    );
    assert!(summary.paused);
    ar.merge_batch_result(&original_items, &worker.queue);
    ar.save();
    let reloaded = AutoRepair::load(dir.path());
    assert_eq!(
        ar.queue.items,
        vec![item_a.clone(), item_b.clone()],
        "同 tid 双项必须各自保留原 kinds"
    );
    assert_eq!(reloaded.queue.items, ar.queue.items);
    assert_eq!(ar.queue.image_slim_selections.get(&tid), Some(&sel));
    assert_eq!(reloaded.queue.image_slim_selections.get(&tid), Some(&sel));

    // 2) remove_batch_item：同 tid 两个原项都在时不盲删第一个；只剩唯一精确原项时可删该项。
    assert!(!ar.remove_batch_item(&original_items, &tid));
    assert_eq!(ar.queue.items, vec![item_a.clone(), item_b.clone()]);
    ar.queue.items = vec![item_b.clone()];
    assert!(
        ar.remove_batch_item(&original_items, &tid),
        "A 已结算移除后，B 作为唯一精确匹配原项应被结算回调移除"
    );
    assert!(ar.queue.items.is_empty());
    assert_eq!(ar.queue.image_slim_selections.get(&tid), Some(&sel));

    // 3) 部分结算 + 反序 worker 剩余项 + 并发重入队：B 保留、A 不复活、新项 C 不被覆盖。
    let mut live = AutoRepair::load(dir.path());
    live.queue.items = vec![item_a.clone(), item_b.clone()];
    let mut w_b = item_b.clone();
    w_b.retry_after_ms = 55_000;
    let wq = AutoRepairQueue {
        items: vec![w_b.clone()],
        image_slim_selections: live.queue.image_slim_selections.clone(),
        ..Default::default()
    };
    live.merge_batch_result(&original_items, &wq);
    assert_eq!(live.queue.items, vec![w_b.clone()]);
    assert_eq!(live.queue.image_slim_selections.get(&tid), Some(&sel));

    // B 也已结算，仅剩用户重入队的 C：merge 移除 A/B，保留 C。
    let mut c_item = item_b.clone();
    c_item.kinds.images = false;
    c_item.kinds.model = true;
    let empty_wq = AutoRepairQueue::default();
    live.queue.items = vec![item_a.clone(), item_b.clone(), c_item.clone()];
    live.merge_batch_result(&original_items, &empty_wq);
    assert_eq!(live.queue.items, vec![c_item]);
    assert!(
        !live.queue.image_slim_selections.contains_key(&tid),
        "没有任何 Pending 图片项后残留选择应被清理"
    );
}
#[test]
fn p1ab_openai_profile_catalog_override_blocks_root_only_target() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "openai", "gpt-old");
    std::fs::write(f.home.join("next.json"), r#"{"models":[{"slug":"gpt-6"}]}"#).unwrap();
    let mut cfg = std::fs::read_to_string(f.home.join("config.toml")).unwrap();
    cfg = cfg.replace(
        "[model_providers.halcyon]",
        "profile = \"work\"\n\n[model_providers.halcyon]",
    );
    cfg.push_str("\n[profiles.work]\nmodel = \"gpt-6\"\nmodel_catalog_json = \"next.json\"\n");
    std::fs::write(f.home.join("config.toml"), cfg).unwrap();

    // 确认 ModelInfoCache 本身已按 active profile 给出 gpt-6 而非根目录 gpt-5。
    let cache = crate::rewrite::ModelInfoCache::new(f.home.clone());
    let info = cache.get().expect("active profile 配置有效");
    assert_eq!(info.default_provider, "openai");
    assert_eq!(info.default_model, "gpt-6");
    assert!(info.available_models.contains("gpt-6"));

    let before_shard = std::fs::read(&f.shard).unwrap();
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "gpt-5".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(
        summary.done, 0,
        "active profile 目录已不含根目录 gpt-5，非显式执行不得借根目录写入: {summary:?}"
    );
    assert_eq!(
        summary.skipped, 1,
        "无 active profile 目录证据应跳过: {summary:?}"
    );
    assert_eq!(
        fixture_db_model(&f),
        ("openai".to_string(), "gpt-old".to_string())
    );
    assert_eq!(std::fs::read(&f.shard).unwrap(), before_shard);

    // 正向对照：active profile 目录中的 gpt-6 可正常作为非显式目标执行。
    let t2 = add_s5_model_task(&f.home, &f.work, "openai", "gpt-old-2");
    let mut ar2 = AutoRepair::load(&f.data_dir);
    ar2.queue.target_provider = "openai".to_string();
    ar2.queue.target_model = "gpt-6".to_string();
    queue_model_item(&mut ar2, &t2, None);
    let s2 =
        ar2.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(s2.done, 1, "active profile 目录内 gpt-6 应正常执行: {s2:?}");
    assert_eq!(
        fixture_db_model_for_tid(&f, &t2),
        ("openai".to_string(), "gpt-6".to_string())
    );
}

#[test]
fn p1ab_oversize_catalog_makes_model_info_cache_none_and_execution_skips() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "openai", "gpt-old");
    let pad_len = (crate::config::MAX_OPTIONAL_MODEL_JSON_BYTES as usize) + 1024;
    let mut body = String::from(r#"{"models":[{"slug":"gpt-5"}],"pad":""#);
    body.push_str(&"x".repeat(pad_len));
    body.push_str("\"}\n");
    std::fs::write(f.home.join("catalog.json"), &body).unwrap();
    assert!(
        std::fs::metadata(f.home.join("catalog.json"))
            .unwrap()
            .len()
            > crate::config::MAX_OPTIONAL_MODEL_JSON_BYTES
    );
    assert!(
        crate::rewrite::ModelInfoCache::new(f.home.clone())
            .get()
            .is_none(),
        "32MiB+ 目录下 ModelInfoCache.get 必须为 None"
    );

    let before_shard = std::fs::read(&f.shard).unwrap();
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "gpt-5".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(
        summary.done, 0,
        "ModelInfoCache.get 为 None 时执行必须 fail closed 跳过: {summary:?}"
    );
    assert_eq!(summary.skipped, 1);
    assert_eq!(
        fixture_db_model(&f),
        ("openai".to_string(), "gpt-old".to_string())
    );
    assert_eq!(std::fs::read(&f.shard).unwrap(), before_shard);
}

#[test]
fn p1b_live_halcyon_callback_none_or_panic_fail_closed_and_static_only_distinct() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "halcyon", "hcy-old-a");
    assert!(crate::rewrite::ModelInfoCache::new(f.home.clone())
        .get()
        .is_some());

    // A) 已安装 live 回调返回 None：不得回退批初静态 halcyon_models。
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.set_halcyon_models(["hcy-live/a".to_string()].into_iter().collect());
    ar.set_live_halcyon_models_provider(|| None);
    ar.queue.target_provider = "halcyon".to_string();
    ar.queue.target_model = "hcy-live/a".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let sa =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(
        sa.done, 0,
        "live 回调返回 None 时不得回退批初静态快照: {sa:?}"
    );
    assert_eq!(sa.skipped, 1);
    assert_eq!(
        fixture_db_model(&f),
        ("halcyon".to_string(), "hcy-old-a".to_string())
    );

    // B) 已安装 live 回调 panic：同样 fail closed。
    let t_b = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-old-b");
    let mut ar_b = AutoRepair::load(&f.data_dir);
    ar_b.set_halcyon_models(["hcy-live/a".to_string()].into_iter().collect());
    ar_b.set_live_halcyon_models_provider(|| -> Option<HashSet<String>> {
        panic!("simulated poisoned routes lock")
    });
    ar_b.queue.target_provider = "halcyon".to_string();
    ar_b.queue.target_model = "hcy-live/a".to_string();
    queue_model_item(&mut ar_b, &t_b, None);
    let sb =
        ar_b.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(sb.done, 0, "live 回调 panic 不得回退批初静态快照: {sb:?}");
    assert_eq!(sb.skipped, 1);
    assert_eq!(
        fixture_db_model_for_tid(&f, &t_b),
        ("halcyon".to_string(), "hcy-old-b".to_string())
    );

    // C) 未安装 live 回调的纯测试静态来源：保留原静态来源语义。
    let t_c = add_s5_model_task(&f.home, &f.work, "halcyon", "hcy-old-c");
    let mut ar_c = AutoRepair::load(&f.data_dir);
    ar_c.set_halcyon_models(["hcy-live/a".to_string()].into_iter().collect());
    ar_c.queue.target_provider = "halcyon".to_string();
    ar_c.queue.target_model = "hcy-live/a".to_string();
    queue_model_item(&mut ar_c, &t_c, None);
    let sc =
        ar_c.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(sc.done, 1, "未安装 live 回调时纯测试静态来源仍有效: {sc:?}");
    assert_eq!(
        fixture_db_model_for_tid(&f, &t_c),
        ("halcyon".to_string(), "hcy-live/a".to_string())
    );
}
#[test]
fn p1c_models_cache_only_openai_and_registry_openai_not_mixed_with_custom_catalog() {
    let raw = br#"{"models":[{"slug":"gpt-5"},{"slug":"gpt-5-mini"}]}"#;
    assert_eq!(
        crate::migration::models_cache_candidates_from_bytes(raw, "openai"),
        vec!["gpt-5".to_string(), "gpt-5-mini".to_string()]
    );
    assert!(
        crate::migration::models_cache_candidates_from_bytes(raw, "relay").is_empty(),
        "无 provider 归属标识的 models_cache 不得给自定义 relay 当正证据"
    );
    let raw_data = br#"{"data":[{"id":"gpt-5"}]}"#;
    assert!(crate::migration::models_cache_candidates_from_bytes(raw_data, "relay").is_empty());

    // 活跃 provider 为 relay 时，relay 目录中的非 hcy 模型不得混入扫描侧 openai 的可用集合。
    let f = setup_model_provider_fixture(
        "relay",
        "relay-only",
        &["relay-only"],
        "openai",
        "relay-only",
    );
    let mut cfg = std::fs::read_to_string(f.home.join("config.toml")).unwrap();
    cfg.push_str(
        "\n[model_providers.relay]\nname = \"Relay\"\nbase_url = \"https://relay.invalid/v1\"\n",
    );
    std::fs::write(f.home.join("config.toml"), cfg).unwrap();
    std::fs::write(
        f.home.join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-5"}]}"#,
    )
    .unwrap();

    let info = ModelInfo::load(&f.home).unwrap();
    assert_eq!(info.default_provider, "relay");
    let reg = crate::model_repair::load_provider_registry_status(&f.home, Some(&info), None);
    assert!(
        crate::model_repair::is_model_available_for_task_provider("gpt-5", "openai", &reg),
        "models_cache 对 openai 自身仍是可用证据"
    );
    assert!(
        !crate::model_repair::is_model_available_for_task_provider("relay-only", "openai", &reg),
        "relay 目录独有模型 relay-only 不得被算进 openai 可用集合"
    );
}

#[test]
fn p1c_scan_enqueue_execute_custom_relay_not_written_with_unattributed_gpt5() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "relay", "hcy-removed/old");
    let mut cfg = std::fs::read_to_string(f.home.join("config.toml")).unwrap();
    cfg.push_str(
        "\n[model_providers.relay]\nname = \"Relay\"\nbase_url = \"https://relay.invalid/v1\"\n",
    );
    std::fs::write(f.home.join("config.toml"), cfg).unwrap();
    std::fs::write(
        f.home.join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-5"}]}"#,
    )
    .unwrap();

    let info = ModelInfo::load(&f.home).unwrap();
    let scanned =
        crate::unified_scan::scan_all_with_options(&f.home, &f.home.join("sessions"), &info, false);
    let task = scanned
        .into_iter()
        .find(|t| t.thread_id == f.tid)
        .expect("扫描应包含 relay 合成任务");
    assert_eq!(
        task.provider_mismatch, None,
        "已注册 relay 不应报提供商失效"
    );
    assert_eq!(task.model_mismatch.as_deref(), Some("hcy-removed/old"));

    let before_shard = std::fs::read(&f.shard).unwrap();
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "gpt-5".to_string();
    assert_eq!(ar.enqueue_unified(&info, std::slice::from_ref(&task)), 1);
    let summary =
        ar.execute_with_probe_summary(None, &f.work, &f.home, &mut |_, _, _, _, _| {}, |_| false);
    assert_eq!(
        summary.done, 0,
        "不得把全局/models_cache 的 gpt-5 写给无目录归属的 relay: {summary:?}"
    );
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.skipped, 1);
    assert_eq!(
        fixture_db_model(&f),
        ("relay".to_string(), "hcy-removed/old".to_string())
    );
    assert_eq!(std::fs::read(&f.shard).unwrap(), before_shard);

    // 正向对照：relay 自身作为 active profile provider 且有明确目录证据时，非显式同源模型修复可用。
    let f2 = setup_model_provider_fixture(
        "relay",
        "relay-next",
        &["relay-next", "relay-good"],
        "relay",
        "relay-old",
    );
    let mut ar2 = AutoRepair::load(&f2.data_dir);
    ar2.queue.target_provider = "relay".to_string();
    ar2.queue.target_model = "relay-next".to_string();
    queue_model_item(&mut ar2, &f2.tid, None);
    let s2 =
        ar2.execute_with_probe_summary(None, &f2.work, &f2.home, &mut |_, _, _, _, _| {}, |_| {
            false
        });
    assert_eq!(s2.done, 1, "relay 明确归属目录内目标可正常执行: {s2:?}");
    assert_eq!(
        fixture_db_model(&f2),
        ("relay".to_string(), "relay-next".to_string())
    );
}
fn p1i_merged_model_image_fixture() -> ModelProviderFixture {
    use base64::Engine;
    let f = setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "openai", "gpt-old");
    let img = image::RgbImage::from_pixel(8, 8, image::Rgb([12, 34, 56]));
    let mut buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut buf, image::ImageFormat::Png)
        .unwrap();
    let url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(buf.into_inner())
    );
    let mut body = std::fs::read_to_string(&f.shard).unwrap();
    for (ordinal, ts) in [(3, "2026-01-01T00:00:03Z"), (4, "2026-01-01T00:00:04Z")] {
        let line = serde_json::json!({
            "timestamp": ts, "ordinal": ordinal, "type": "response_item",
            "payload": {
                "type": "function_call_output", "call_id": format!("c{ordinal}"),
                "output": [{ "type": "input_image", "image_url": url }]
            }
        });
        body.push_str(&format!("{}\n", line));
    }
    std::fs::write(&f.shard, body).unwrap();

    let page = crate::image_slim::list_thread_images(&f.home, &f.tid, None, None).unwrap();
    assert!(page.writable && page.items.len() == 2);
    let overrides = vec![crate::image_slim::ImageSlimOverride {
        image_id: page.items[0].image_id.clone(),
        action: crate::image_slim::ImageSlimAction::Slim,
    }];
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "gpt-5".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    let rep = ar
        .enqueue_image_slim_selection(&f.home, &f.tid, &page.source_fingerprint, &overrides)
        .unwrap();
    assert_eq!(rep.enqueued, 1);
    assert_eq!(ar.queue.items.len(), 1, "图片选择应合入已有模型项");
    assert!(ar.queue.items[0].kinds.model && ar.queue.items[0].kinds.images);
    assert!(ar.queue.image_slim_selections.contains_key(&f.tid));
    ar.save();
    f
}

#[test]
fn p1i_partial_images_done_model_pause_leaves_model_only_and_resumes() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = p1i_merged_model_image_fixture();
    let initial_len = std::fs::metadata(&f.shard).unwrap().len();

    let mut worker = AutoRepair::load(&f.data_dir);
    let original_items = worker.queue.items.clone();
    let mut live = worker.clone();
    let shard_for_running = f.shard.clone();
    // 确定性外部 Codex 守卫：图片瘦身改写落盘后（分片字节收缩）视为外部 Codex 启动，模型尚未执行即中止。
    let running = move |_pids: &[u32]| {
        std::fs::metadata(&shard_for_running)
            .map(|m| m.len() < initial_len)
            .unwrap_or(false)
    };
    let summary1 = {
        let mut cb = |_: usize, _: usize, tid: &str, _: RepairOutcome, _: u64| {
            live.remove_batch_item(&original_items, tid);
        };
        worker.execute_with_probe_summary(None, &f.work, &f.home, &mut cb, running)
    };
    assert!(summary1.paused, "图片后 Codex 启动应暂停: {summary1:?}");
    assert!(
        summary1.items.iter().all(|e| e.thread_id != f.tid),
        "暂停项不得伪造 BatchRepairEntry: {summary1:?}"
    );
    assert!(
        AutoRepair::load_history(&f.data_dir)
            .iter()
            .all(|r| r.thread_id != f.tid),
        "暂停项不得伪造完成历史"
    );

    live.merge_batch_result(&original_items, &worker.queue);
    live.save();
    let mut reloaded = AutoRepair::load(&f.data_dir);
    assert_eq!(reloaded.queue.items.len(), 1);
    let rem = &reloaded.queue.items[0];
    assert!(
        rem.kinds.model && !rem.kinds.images,
        "merge/save/reload 后应只剩 model 待执行，已完成的 images 位须清除: {rem:?}"
    );
    assert!(
        !reloaded.queue.image_slim_selections.contains_key(&f.tid),
        "已完成图片选择的旧指纹 selection 必须消费清理"
    );

    // 第二次（Codex 已退出）继续执行剩余 model，不再重跑 images，也不误报指纹变化。
    let summary2 = reloaded.execute_with_probe_summary(
        None,
        &f.work,
        &f.home,
        &mut |_, _, _, _, _| {},
        |_| false,
    );
    assert_eq!(
        summary2.done, 1,
        "剩余 model 第二次应正常完成: {summary2:?}"
    );
    assert_eq!(summary2.failed, 0, "不得再报旧指纹变化失败: {summary2:?}");
    assert!(!summary2.paused && summary2.remaining == 0);
    assert_eq!(summary2.items.len(), 1);
    assert!(
        summary2.items[0].kinds.model && !summary2.items[0].kinds.images,
        "第二次真实结算事件 kinds 应只含 model: {:?}",
        summary2.items[0].kinds
    );
    assert_eq!(
        fixture_db_model(&f),
        ("openai".to_string(), "gpt-5".to_string())
    );
    let recs: Vec<_> = AutoRepair::load_history(&f.data_dir)
        .into_iter()
        .filter(|r| r.thread_id == f.tid)
        .collect();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].outcome, "done");
    assert!(recs[0].kinds.model && !recs[0].kinds.images);
}

#[test]
fn p1i_partial_images_done_model_retry_later_consumes_images_and_resumes() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = p1i_merged_model_image_fixture();
    let build_dir = f.home.join("mock-writer-busy");
    std::fs::create_dir_all(&build_dir).unwrap();
    let src = r#"
use std::io::{self, BufRead, Write};
fn num_field(line: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\":");
    let start = line.find(&pat)? + pat.len();
    let digits: String = line[start..].chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}
fn main() {
    let stdin = io::stdin();
    let mut out = io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() { continue; }
        let id = num_field(&line, "id").unwrap_or(1);
        if line.contains("\"initialize\"") {
            let _ = writeln!(out, "{{\"id\":{id},\"result\":{{\"userAgent\":\"mock\"}}}}");
        } else if line.contains("\"thread/resume\"") {
            let _ = writeln!(out, "{{\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"thread already has an active writer\"}}}}");
        } else if line.contains("\"id\"") {
            let _ = writeln!(out, "{{\"id\":{id},\"result\":{{}}}}");
        } else { continue; }
        let _ = out.flush();
    }
}
"#;
    let src_path = build_dir.join("mock_busy.rs");
    std::fs::write(&src_path, src).unwrap();
    let exe_path = build_dir.join(format!("mock-busy{}", std::env::consts::EXE_SUFFIX));
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let out = std::process::Command::new(rustc)
        .args(["--edition=2021"])
        .arg(&src_path)
        .arg("-o")
        .arg(&exe_path)
        .output()
        .expect("编译 active-writer mock 失败");
    assert!(
        out.status.success(),
        "rustc failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut worker = AutoRepair::load(&f.data_dir);
    let original_items = worker.queue.items.clone();
    let mut live = worker.clone();
    let summary1 = {
        let mut cb = |_: usize, _: usize, tid: &str, _: RepairOutcome, _: u64| {
            live.remove_batch_item(&original_items, tid);
        };
        worker.execute_with_probe_summary(Some(&exe_path), &f.work, &f.home, &mut cb, |_| false)
    };
    assert!(
        summary1.paused,
        "active writer RetryLater 后队列仍有 Pending 项: {summary1:?}"
    );
    assert!(
        summary1.items.is_empty(),
        "RetryLater 项不得写完成事件: {summary1:?}"
    );

    live.merge_batch_result(&original_items, &worker.queue);
    live.save();
    let mut reloaded = AutoRepair::load(&f.data_dir);
    assert_eq!(reloaded.queue.items.len(), 1);
    let rem = &reloaded.queue.items[0];
    assert!(
        rem.kinds.model && !rem.kinds.images,
        "RetryLater 剩余项应只剩 model 位: {rem:?}"
    );
    assert!(rem.retry_after_ms > 0, "RetryLater 应保留重试时间");
    assert!(
        !reloaded.queue.image_slim_selections.contains_key(&f.tid),
        "RetryLater 不得保留已消费图片选择"
    );
    assert!(AutoRepair::load_history(&f.data_dir).is_empty());

    reloaded.queue.items[0].retry_after_ms = 0;
    let summary2 = reloaded.execute_with_probe_summary(
        None,
        &f.work,
        &f.home,
        &mut |_, _, _, _, _| {},
        |_| false,
    );
    assert_eq!(
        summary2.done, 1,
        "RetryLater 后剩余 model 可正常继续: {summary2:?}"
    );
    assert_eq!(summary2.failed, 0);
    assert_eq!(summary2.items[0].kinds, RepairKinds::model_only());
    assert_eq!(
        fixture_db_model(&f),
        ("openai".to_string(), "gpt-5".to_string())
    );
}

#[test]
fn p1i_subset_merge_ambiguity_conservatively_keeps_live_items() {
    let dir = tempfile::tempdir().unwrap();
    let tid = uuid::Uuid::new_v4().to_string();
    let mut o1 = merge_test_item(&tid, "m-a", false);
    o1.target_provider = None;
    o1.target_model = None;
    o1.kinds.images = true;
    let mut o2 = merge_test_item(&tid, "m-a", false);
    o2.target_provider = None;
    o2.target_model = None;
    o2.kinds.roots = true;
    let mut ar = AutoRepair::load(dir.path());
    ar.queue.items = vec![o1.clone(), o2.clone()];
    ar.queue.image_slim_selections.insert(
        tid.clone(),
        crate::image_slim::ImageSlimSelection {
            source_fingerprint: "fp-keep".to_string(),
            slim_image_ids: vec!["img-keep".to_string()],
        },
    );
    let original_items = ar.queue.items.clone();

    // 两个原项都收缩为相同的 {model}，子集匹配无法唯一一一对应：保守保留当前项与选择。
    let w1 = {
        let mut w = o1.clone();
        w.kinds.images = false;
        w.kinds.roots = false;
        w
    };
    let w2 = w1.clone();
    let wq = AutoRepairQueue {
        items: vec![w1, w2],
        image_slim_selections: ar.queue.image_slim_selections.clone(),
        ..Default::default()
    };
    ar.merge_batch_result(&original_items, &wq);
    assert_eq!(
        ar.queue.items,
        vec![o1, o2],
        "子集匹配多候选歧义时必须保守保留当前队列项，不覆盖不丢失"
    );
    assert_eq!(
        ar.queue
            .image_slim_selections
            .get(&tid)
            .map(|s| s.slim_image_ids.as_slice()),
        Some(["img-keep".to_string()].as_slice())
    );
}
fn p1r_compile_selective_writer_mock(build_dir: &Path) -> PathBuf {
    std::fs::create_dir_all(build_dir).unwrap();
    let src = r##"
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
fn str_field(line: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let start = line.find(&pat)? + pat.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}
fn num_field(line: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\":");
    let start = line.find(&pat)? + pat.len();
    let digits: String = line[start..].chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}
fn main() {
    let home = PathBuf::from(std::env::var("CODEX_HOME").unwrap_or_default());
    let stdin = io::stdin();
    let mut out = io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() { continue; }
        let id = num_field(&line, "id").unwrap_or(1);
        if line.contains("\"initialize\"") {
            let _ = writeln!(out, "{{\"id\":{id},\"result\":{{\"userAgent\":\"mock\"}}}}");
        } else if line.contains("\"thread/resume\"") {
            let tid = str_field(&line, "threadId").unwrap_or_default();
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(home.join("mock-resumes.txt")) {
                let _ = writeln!(f, "resume:{tid}");
            }
            let busy = fs::read_to_string(home.join("mock-busy-tid.txt")).unwrap_or_default().trim().to_string();
            if tid == busy {
                let _ = writeln!(out, "{{\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"thread already has an active writer\"}}}}");
            } else if str_field(&line, "cwd").is_some() {
                let _ = writeln!(out, "{{\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"mock cwd use fast fallback\"}}}}");
            } else {
                let model = str_field(&line, "model").unwrap_or_else(|| "gpt-5".to_string());
                let prov = str_field(&line, "modelProvider").unwrap_or_else(|| "openai".to_string());
                let _ = writeln!(out, "{{\"id\":{id},\"result\":{{\"thread\":{{\"id\":\"{tid}\"}},\"model\":\"{model}\",\"modelProvider\":\"{prov}\"}}}}");
            }
        } else if line.contains("\"id\"") {
            let _ = writeln!(out, "{{\"id\":{id},\"result\":{{}}}}");
        } else { continue; }
        let _ = out.flush();
    }
}
"##;
    let src_path = build_dir.join("mock_selective_busy.rs");
    std::fs::write(&src_path, src).unwrap();
    let exe_path = build_dir.join(format!(
        "mock-selective-busy{}",
        std::env::consts::EXE_SUFFIX
    ));
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let out = std::process::Command::new(rustc)
        .args(["--edition=2021"])
        .arg(&src_path)
        .arg("-o")
        .arg(&exe_path)
        .output()
        .expect("编译 selective writer mock 失败");
    assert!(
        out.status.success(),
        "rustc failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    exe_path
}

fn p1r_assert_retry_later_merge_disk_consistent(
    f: &ModelProviderFixture,
    live: &mut AutoRepair,
    original_items: &[QueueItem],
    worker_queue: &AutoRepairQueue,
    t2: &str,
) {
    live.merge_batch_result(original_items, worker_queue);
    live.save();
    let reloaded = AutoRepair::load(&f.data_dir);
    assert_eq!(
        reloaded.queue.items.len(),
        1,
        "Done 项移除后应只剩 RetryLater 项: {:?}",
        reloaded.queue.items
    );
    let rem = &reloaded.queue.items[0];
    assert_eq!(rem.thread_id, t2);
    assert_eq!(rem.status, QueueStatus::Pending);
    assert!(rem.retry_after_ms > 0, "重试项须保留 retry_after_ms");
    assert_eq!(reloaded.queue.items, live.queue.items);
    let file_text = std::fs::read_to_string(f.data_dir.join("auto-repair-queue.json")).unwrap();
    let file_json: serde_json::Value = serde_json::from_str(&file_text).unwrap();
    assert_eq!(
        file_json["items"],
        serde_json::to_value(&reloaded.queue.items).unwrap(),
        "落盘队列文件 items 必须与重新加载后的内存队列一致"
    );
}

#[test]
fn p1r_model_retry_later_after_done_does_not_oob_or_skip_third() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "openai", "gpt-old");
    let t2 = add_s5_model_task(&f.home, &f.work, "openai", "gpt-old");
    let t3 = add_s5_model_task(&f.home, &f.work, "openai", "gpt-old");
    std::fs::write(f.home.join("mock-busy-tid.txt"), t2.as_bytes()).unwrap();
    let mock_exe = p1r_compile_selective_writer_mock(&f.home.join("mock-selective"));

    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.target_provider = "openai".to_string();
    ar.queue.target_model = "gpt-5".to_string();
    queue_model_item(&mut ar, &f.tid, None);
    queue_model_item(&mut ar, &t2, None);
    queue_model_item(&mut ar, &t3, None);
    ar.save();

    let mut worker = AutoRepair::load(&f.data_dir);
    let original_items = worker.queue.items.clone();
    let mut live = worker.clone();
    let summary1 = {
        let mut cb = |_: usize, _: usize, tid: &str, _: RepairOutcome, _: u64| {
            live.remove_batch_item(&original_items, tid);
        };
        worker.execute_with_probe_summary(Some(&mock_exe), &f.work, &f.home, &mut cb, |_| false)
    };
    assert_eq!(
        summary1.remaining, 1,
        "仅 RetryLater 第 2 项剩余 1 个 Pending（第 3 项已继续处理）: {summary1:?}"
    );
    assert_eq!(summary1.failed, 0, "不得有失败项: {summary1:?}");
    assert_eq!(
        summary1.done, 2,
        "第 1 项与第 3 项都应完成 Done: {summary1:?}"
    );
    assert!(summary1.items.iter().all(|e| e.thread_id != t2));
    assert!(summary1
        .items
        .iter()
        .any(|e| e.thread_id == f.tid && e.outcome == RepairOutcome::Done));
    assert!(summary1
        .items
        .iter()
        .any(|e| e.thread_id == t3 && e.outcome == RepairOutcome::Done));
    // mock app-server 不直接写 DB；通过 mock 收到的真实 resume 顺序证明 t1→t2→t3 均被处理（t2 busy 后未跳过 t3）。
    let resumes = std::fs::read_to_string(f.home.join("mock-resumes.txt")).unwrap();
    assert_eq!(
        resumes.lines().collect::<Vec<_>>(),
        vec![
            format!("resume:{}", f.tid),
            format!("resume:{t2}"),
            format!("resume:{t3}")
        ],
        "mock 应按序收到 t1、t2、t3 的 thread/resume（t2 RetryLater 后 t3 继续）"
    );
    assert_eq!(
        fixture_db_model_for_tid(&f, &t2),
        ("openai".to_string(), "gpt-old".to_string())
    );
    p1r_assert_retry_later_merge_disk_consistent(
        &f,
        &mut live,
        &original_items,
        &worker.queue,
        &t2,
    );
}

#[test]
fn p1r_cwd_retry_later_after_done_does_not_oob_or_skip_third() {
    let _serial = crate::MIGRATION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = setup_model_provider_fixture("openai", "gpt-5", &["gpt-5"], "openai", "gpt-old");
    let t2 = add_s5_model_task(&f.home, &f.work, "openai", "gpt-old");
    let t3 = add_s5_model_task(&f.home, &f.work, "openai", "gpt-old");
    std::fs::write(f.home.join("mock-busy-tid.txt"), t2.as_bytes()).unwrap();
    let mock_exe = p1r_compile_selective_writer_mock(&f.home.join("mock-selective-cwd"));

    let target_cwd = f.home.join("cwd-repaired-target");
    std::fs::create_dir_all(&target_cwd).unwrap();
    let target_str = target_cwd.to_string_lossy().to_string();
    let mk_cwd_item = |tid: &str| QueueItem {
        thread_id: tid.to_string(),
        title: None,
        project: None,
        status: QueueStatus::Pending,
        migration_from: None,
        target_provider: None,
        target_model: None,
        target_cwd: Some(target_str.clone()),
        requires_validation: false,
        automatic: false,
        retry_after_ms: 0,
        kinds: RepairKinds {
            model: false,
            migration: false,
            cwd: true,
            roots: false,
            lineage: false,
            images: false,
        },
    };
    let mut ar = AutoRepair::load(&f.data_dir);
    ar.queue.items = vec![mk_cwd_item(&f.tid), mk_cwd_item(&t2), mk_cwd_item(&t3)];
    ar.save();

    let mut worker = AutoRepair::load(&f.data_dir);
    let original_items = worker.queue.items.clone();
    let mut live = worker.clone();
    let summary1 = {
        let mut cb = |_: usize, _: usize, tid: &str, _: RepairOutcome, _: u64| {
            live.remove_batch_item(&original_items, tid);
        };
        worker.execute_with_probe_summary(Some(&mock_exe), &f.work, &f.home, &mut cb, |_| false)
    };
    assert_eq!(
        summary1.remaining, 1,
        "cwd 仅 RetryLater 第 2 项剩余 1 个 Pending（第 3 项已继续处理）: {summary1:?}"
    );
    assert_eq!(summary1.failed, 0, "cwd 不得有失败项: {summary1:?}");
    assert_eq!(
        summary1.done, 2,
        "cwd 第 1 项与第 3 项都应完成 Done: {summary1:?}"
    );
    assert!(summary1.items.iter().all(|e| e.thread_id != t2));
    assert_eq!(
        fixture_db_model_for_tid(&f, &t3),
        ("openai".to_string(), "gpt-old".to_string())
    );
    p1r_assert_retry_later_merge_disk_consistent(
        &f,
        &mut live,
        &original_items,
        &worker.queue,
        &t2,
    );
}
