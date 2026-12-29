//! 只读扫描的提供商与模型状态口径：全局默认 provider 不误伤其他合法 provider 的任务。

use std::path::{Path, PathBuf};

use halcyon_core::auto_repair::AutoRepair;
use halcyon_core::config::{EffectiveCompat, EntryModel, Preset, Route};
use halcyon_core::model_repair::scan_model_mismatches;
use halcyon_core::rewrite::ModelInfo;
use halcyon_core::task_center::{list_tasks, TaskFilter};
use halcyon_core::unified_scan::scan_all_with_options;
use serde_json::json;
use tempfile::TempDir;

fn mk_route(name: &str, model: &str) -> Route {
    Route {
        name: name.to_string(),
        display_name: name.to_string(),
        enabled: true,
        preset: Preset::Generic,
        upstream: "https://example.invalid/v1".to_string(),
        models: vec![EntryModel {
            id: model.to_string(),
            ..Default::default()
        }],
        web_search: "note".to_string(),
        web_search_note_max: 20,
        balance: None,
        compat: EffectiveCompat::default(),
        keys: Vec::new(),
        keys_explicit: false,
    }
}

fn setup_home(config_extra: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let home = dir.path();
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n\n{config_extra}"
        ),
    )
    .unwrap();
    dir
}

fn add_task(home: &Path, provider: &str, model: &str) -> (String, PathBuf) {
    let tid = uuid::Uuid::new_v4().to_string();
    let shard = home
        .join("sessions")
        .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
    let cwd = home.to_string_lossy().into_owned();
    let settings = json!({
        "model": model, "model_provider_id": provider, "cwd": cwd,
        "reasoning_effort": "low",
        "approval_policy": "never", "approvals_reviewer": "user",
        "permission_profile": {"type": "disabled"},
        "collaboration_mode": {"mode": "default", "settings": {"model": model, "reasoning_effort": "low"}}
    });
    let lines = [
        json!({
            "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
            "payload": {"id": tid, "session_id": tid, "model_provider": provider, "cwd": cwd, "timestamp": "2026-01-01T00:00:00Z", "thread_source": "user"}
        }),
        json!({
            "timestamp": "2026-01-01T00:00:02Z", "ordinal": 2, "type": "event_msg",
            "payload": {"type": "thread_settings_applied", "thread_id": tid, "thread_settings": settings}
        }),
    ];
    let body: String = lines
        .iter()
        .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
        .collect();
    std::fs::write(&shard, body).unwrap();

    let db_path = home.join("state_5.sqlite");
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS threads (
            id TEXT PRIMARY KEY, title TEXT, name TEXT, project_id TEXT, cwd TEXT,
            model_provider TEXT, model TEXT, reasoning_effort TEXT, thread_source TEXT,
            archived INTEGER, created_at INTEGER, updated_at INTEGER, rollout_path TEXT,
            source TEXT, attached_thread_parent_id TEXT
        );",
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads (id, title, cwd, model_provider, model, reasoning_effort, thread_source, archived, created_at, updated_at, rollout_path, source) VALUES (?1, 't', ?2, ?3, ?4, 'low', 'user', 0, 1, 2, ?5, 'vscode')",
        rusqlite::params![tid, cwd, provider, model, shard.to_string_lossy()],
    )
    .unwrap();
    drop(db);
    (tid, shard)
}

#[test]
fn halcyon_and_openai_tasks_not_flagged_provider_mismatch_under_global_openai() {
    let dir = setup_home("");
    let home = dir.path();
    let (hcy_tid, _) = add_task(home, "halcyon", "hcy-kimi/k3.2-flash");
    let (oa_tid, _) = add_task(home, "openai", "gpt-5");
    let routes = vec![mk_route("kimi", "k3.2-flash")];
    let info = ModelInfo::load_with_routes(home, &routes).unwrap();
    assert_eq!(info.default_provider, "openai");

    let summaries = list_tasks(home, Some(&info), &TaskFilter::default());
    for tid in [&hcy_tid, &oa_tid] {
        let s = summaries.iter().find(|s| &s.thread_id == tid).unwrap();
        assert_eq!(
            s.provider_mismatch, None,
            "tid={tid} 不应报 providerMismatch"
        );
        assert_eq!(s.provider_issue_kind, None);
        assert_eq!(s.model_mismatch, None, "tid={tid} 不应报 modelMismatch");
        assert!(s.can_migrate || s.model_provider.as_deref() == Some("openai"));
        let v = serde_json::to_value(s).unwrap();
        assert!(v.get("providerIssueKind").is_none() || v["providerIssueKind"].is_null());
    }
    let scanned = scan_model_mismatches(&home.join("sessions"), &info);
    assert!(
        !scanned
            .iter()
            .any(|t| t.thread_id == hcy_tid || t.thread_id == oa_tid),
        "model_repair 扫描也不应把合法 halcyon/openai 任务标为异常: {scanned:?}"
    );
    let unified = scan_all_with_options(home, &home.join("sessions"), &info, false);
    assert!(
        !unified
            .iter()
            .any(|t| t.thread_id == hcy_tid || t.thread_id == oa_tid),
        "unified_scan 不应出现合法任务: {unified:?}"
    );
}

#[test]
fn registered_custom_legal_and_unregistered_custom_still_flagged_with_migration_split() {
    let dir = setup_home(
        "[model_providers.relay_x]\nname = \"Relay\"\nbase_url = \"https://relay.example.invalid/v1\"\n",
    );
    let home = dir.path();
    let (reg_tid, _) = add_task(home, "relay_x", "m-x");
    let (unreg_tid, _) = add_task(home, "legacy_custom", "m-y");
    let routes = vec![mk_route("kimi", "k3.2-flash")];
    let info = ModelInfo::load_with_routes(home, &routes).unwrap();

    let summaries = list_tasks(home, Some(&info), &TaskFilter::default());
    let reg = summaries.iter().find(|s| s.thread_id == reg_tid).unwrap();
    assert_eq!(
        reg.provider_mismatch, None,
        "已登记的其他 custom provider 合法"
    );
    assert_eq!(reg.model_mismatch, None);

    let unreg = summaries.iter().find(|s| s.thread_id == unreg_tid).unwrap();
    assert_eq!(
        unreg.provider_mismatch.as_deref(),
        Some("legacy_custom"),
        "未登记 custom 必须仍标提供商问题"
    );
    assert_eq!(unreg.provider_issue_kind.as_deref(), Some("missing"));
    assert_eq!(unreg.model_mismatch, None);
    let v = serde_json::to_value(unreg).unwrap();
    assert_eq!(v["providerIssueKind"], "missing");
    assert_eq!(v["providerMismatch"], "legacy_custom");
    assert!(
        unreg.can_migrate,
        "未登记遗留任务仍允许跨提供商迁移以脱离坏源"
    );
    assert!(unreg.migrate_block_reason.is_none());

    let scanned = scan_model_mismatches(&home.join("sessions"), &info);
    assert!(scanned.iter().all(|t| t.thread_id != reg_tid));
    let sc = scanned.iter().find(|t| t.thread_id == unreg_tid).unwrap();
    assert_eq!(sc.provider_mismatch.as_deref(), Some("legacy_custom"));
}

#[test]
fn deleted_kimi2_route_only_model_mismatch_not_masked_by_stale_catalog() {
    let dir = TempDir::new().unwrap();
    let home = dir.path();
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "model_provider = \"openai\"\nmodel = \"gpt-5\"\nmodel_catalog_json = \"halcyon-model-catalog.json\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
    )
    .unwrap();
    // 磁盘目录文件残留已删除的 kimi2 模型，不能被其掩盖。
    std::fs::write(
        home.join("halcyon-model-catalog.json"),
        r#"{"models":[{"slug":"hcy-kimi/k3.2-flash"},{"slug":"hcy-kimi2/k3.2-flash"}]}"#,
    )
    .unwrap();
    let (tid, _) = add_task(home, "halcyon", "hcy-kimi2/k3.2-flash");
    let routes = vec![mk_route("kimi", "k3.2-flash")];
    let info = ModelInfo::load_with_routes(home, &routes).unwrap();

    let summaries = list_tasks(home, Some(&info), &TaskFilter::default());
    let s = summaries.iter().find(|s| s.thread_id == tid).unwrap();
    assert_eq!(
        s.provider_mismatch, None,
        "kimi2 删除是模型问题不是提供商问题"
    );
    assert_eq!(s.provider_issue_kind, None);
    assert_eq!(s.model_mismatch.as_deref(), Some("hcy-kimi2/k3.2-flash"));

    let scanned = scan_model_mismatches(&home.join("sessions"), &info);
    let st = scanned.iter().find(|t| t.thread_id == tid).unwrap();
    assert_eq!(st.provider_mismatch, None);
    assert_eq!(st.provider_issue_kind, None);
    assert_eq!(st.model_mismatch.as_deref(), Some("hcy-kimi2/k3.2-flash"));

    let unified = scan_all_with_options(home, &home.join("sessions"), &info, false);
    let ut = unified.iter().find(|t| t.thread_id == tid).unwrap();
    assert_eq!(ut.provider_mismatch, None);
    assert_eq!(ut.provider_issue_kind, None);
    assert_eq!(ut.model_mismatch.as_deref(), Some("hcy-kimi2/k3.2-flash"));
    let uv = serde_json::to_value(ut).unwrap();
    assert_eq!(uv["modelMismatch"], "hcy-kimi2/k3.2-flash");
    assert!(uv.get("providerMismatch").is_none());
}

#[test]
fn hcy_model_on_openai_is_model_issue_and_cross_provider_can_migrate_unregressed() {
    let dir = setup_home("");
    let home = dir.path();
    let (oa_bad_tid, _) = add_task(home, "openai", "hcy-kimi/k3.2-flash");
    let (hcy_tid, _) = add_task(home, "halcyon", "hcy-kimi/k3.2-flash");
    let routes = vec![mk_route("kimi", "k3.2-flash")];
    let info = ModelInfo::load_with_routes(home, &routes).unwrap();

    let summaries = list_tasks(home, Some(&info), &TaskFilter::default());
    let oa_bad = summaries
        .iter()
        .find(|s| s.thread_id == oa_bad_tid)
        .unwrap();
    assert_eq!(oa_bad.provider_mismatch, None, "openai 是已登记官方提供商");
    assert_eq!(
        oa_bad.model_mismatch.as_deref(),
        Some("hcy-kimi/k3.2-flash"),
        "hcy 模型在 openai 下前缀不兼容属于模型失效"
    );

    let hcy = summaries.iter().find(|s| s.thread_id == hcy_tid).unwrap();
    assert_eq!(hcy.provider_mismatch, None);
    assert_eq!(hcy.model_mismatch, None);
    assert!(
        hcy.can_migrate,
        "跨 provider 迁移资格必须与 providerMismatch 拆开，halcyon -> openai 仍可迁移"
    );
    assert!(hcy.migrate_block_reason.is_none());
    let unified = scan_all_with_options(home, &home.join("sessions"), &info, false);
    let u_oa = unified.iter().find(|t| t.thread_id == oa_bad_tid).unwrap();
    assert_eq!(u_oa.provider_mismatch, None);
    assert_eq!(u_oa.model_mismatch.as_deref(), Some("hcy-kimi/k3.2-flash"));
}

#[test]
fn registered_halcyon_without_usable_base_url_reports_unavailable_not_model_issue() {
    let dir = TempDir::new().unwrap();
    let home = dir.path();
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    // halcyon 是已知/已登记提供商，但 config.toml 中缺少代理 base_url -> 配置不可用（提供商失效）。
    std::fs::write(
        home.join("config.toml"),
        "model_provider = \"openai\"\nmodel = \"gpt-5\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\n",
    )
    .unwrap();
    let (tid, _) = add_task(home, "halcyon", "hcy-kimi/k3.2-flash");
    let routes = vec![mk_route("kimi", "k3.2-flash")];
    let info = ModelInfo::load_with_routes(home, &routes).unwrap();

    let summaries = list_tasks(home, Some(&info), &TaskFilter::default());
    let s = summaries.iter().find(|s| s.thread_id == tid).unwrap();
    assert_eq!(s.provider_mismatch.as_deref(), Some("halcyon"));
    assert_eq!(s.provider_issue_kind.as_deref(), Some("unavailable"));
    assert_eq!(s.model_mismatch, None, "提供商失效时不应再叠加模型失效");

    let scanned = scan_model_mismatches(&home.join("sessions"), &info);
    let st = scanned.iter().find(|t| t.thread_id == tid).unwrap();
    assert_eq!(st.provider_issue_kind.as_deref(), Some("unavailable"));
    assert_eq!(st.model_mismatch, None);
}

#[test]
fn s2_openai_model_verdict_invariant_to_global_default_provider() {
    let routes = vec![mk_route("kimi", "k3.2-flash")];
    let mut verdicts = Vec::new();
    for (gp, gm) in [("openai", "gpt-5"), ("halcyon", "hcy-kimi/k3.2-flash")] {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "model_provider = \"{gp}\"\nmodel = \"{gm}\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n"
            ),
        )
        .unwrap();
        std::fs::write(
            home.join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-5"}]}"#,
        )
        .unwrap();
        let (tid, _) = add_task(home, "openai", "gpt-5-retired");
        let info = ModelInfo::load_with_routes(home, &routes).unwrap();
        let summaries = list_tasks(home, Some(&info), &TaskFilter::default());
        let m = summaries
            .iter()
            .find(|s| s.thread_id == tid)
            .unwrap()
            .model_mismatch
            .clone();
        verdicts.push(m);
    }
    assert_eq!(
        verdicts[0], verdicts[1],
        "同一 openai 任务的 modelMismatch 不得随全局默认 provider 改变而翻转"
    );
    assert_eq!(verdicts[0].as_deref(), Some("gpt-5-retired"));
}

#[test]
fn s2_task_center_and_model_scan_share_provider_model_chip_sources() {
    let dir = setup_home("");
    let home = dir.path();
    std::fs::write(
        home.join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-5"}]}"#,
    )
    .unwrap();
    let (t_a, _) = add_task(home, "legacy_unreg", "m-x");
    let (t_b, shard_b) = add_task(home, "openai", "gpt-5");
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute(
        "UPDATE threads SET model_provider = NULL WHERE id = ?1",
        [&t_a],
    )
    .unwrap();
    drop(db);
    let raw_b = std::fs::read_to_string(&shard_b)
        .unwrap()
        .replace("gpt-5", "gpt-retired");
    std::fs::write(&shard_b, raw_b).unwrap();

    let routes = vec![mk_route("kimi", "k3.2-flash")];
    let info = ModelInfo::load_with_routes(home, &routes).unwrap();
    let summaries = list_tasks(home, Some(&info), &TaskFilter::default());
    let scanned = scan_model_mismatches(&home.join("sessions"), &info);
    let unified = scan_all_with_options(home, &home.join("sessions"), &info, false);

    let a_list = summaries.iter().find(|s| s.thread_id == t_a).unwrap();
    let a_scan = scanned.iter().find(|t| t.thread_id == t_a).unwrap();
    assert_eq!(a_list.provider_mismatch.as_deref(), Some("legacy_unreg"));
    assert_eq!(a_list.provider_issue_kind.as_deref(), Some("missing"));
    assert_eq!(a_list.provider_mismatch, a_scan.provider_mismatch);
    assert_eq!(a_list.model_mismatch, a_scan.model_mismatch);

    let b_list = summaries.iter().find(|s| s.thread_id == t_b).unwrap();
    let b_scan = scanned.iter().find(|t| t.thread_id == t_b).unwrap();
    let b_uni = unified.iter().find(|t| t.thread_id == t_b).unwrap();
    assert_eq!(b_list.provider_mismatch, None);
    assert_eq!(
        b_list.model_mismatch.as_deref(),
        Some("gpt-retired"),
        "权威 thread_settings_applied model 与 DB 缓存列不一致时应按权威模型判定"
    );
    assert_eq!(b_list.model_mismatch, b_scan.model_mismatch);
    assert_eq!(b_list.model_mismatch, b_uni.model_mismatch);

    let none_info = list_tasks(home, None, &TaskFilter::default());
    let a_none = none_info.iter().find(|s| s.thread_id == t_a).unwrap();
    assert_eq!(a_none.provider_mismatch.as_deref(), Some("legacy_unreg"));
    assert_eq!(a_none.model_mismatch, None);
}

#[test]
fn s2fix_null_db_provider_falls_back_for_display_filter_and_migration() {
    let dir = setup_home("");
    let home = dir.path();
    let (t1, _) = add_task(home, "halcyon", "hcy-kimi/k3.2-flash");
    let (t2, _) = add_task(home, "openai", "gpt-5");
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute(
        "UPDATE threads SET model_provider = NULL WHERE id IN (?1, ?2)",
        rusqlite::params![t1, t2],
    )
    .unwrap();
    drop(db);
    let routes = vec![mk_route("kimi", "k3.2-flash")];
    let info = ModelInfo::load_with_routes(home, &routes).unwrap();

    let summaries = list_tasks(home, Some(&info), &TaskFilter::default());
    let s1 = summaries.iter().find(|s| s.thread_id == t1).unwrap();
    assert_eq!(s1.provider_mismatch, None);
    assert_eq!(
        s1.model_provider.as_deref(),
        Some("halcyon"),
        "公开 TaskSummary.model_provider 应与诊断所用有效 provider 一致"
    );
    assert!(
        s1.can_migrate,
        "DB provider=NULL 但分片 provider=halcyon 时迁移源应为 halcyon: {:?}",
        s1.migrate_block_reason
    );
    assert_eq!(s1.migrate_block_reason, None);

    let s2 = summaries.iter().find(|s| s.thread_id == t2).unwrap();
    assert_eq!(s2.model_provider.as_deref(), Some("openai"));
    assert!(!s2.can_migrate);
    assert_eq!(
        s2.migrate_block_reason.as_deref(),
        Some("提供商已与当前活跃提供商一致，无需迁移"),
        "源 provider 已从分片权威识别为全局默认时阻断原因应准确"
    );

    let halcyon_only = list_tasks(
        home,
        Some(&info),
        &TaskFilter {
            provider: Some("halcyon".to_string()),
            ..Default::default()
        },
    );
    assert!(halcyon_only.iter().any(|s| s.thread_id == t1));
    assert!(!halcyon_only.iter().any(|s| s.thread_id == t2));

    let openai_only = list_tasks(
        home,
        Some(&info),
        &TaskFilter {
            provider: Some("openai".to_string()),
            ..Default::default()
        },
    );
    assert!(openai_only.iter().any(|s| s.thread_id == t2));
    assert!(!openai_only.iter().any(|s| s.thread_id == t1));
}

#[test]
fn s2fix_authority_model_drives_summary_display_and_unified_agree() {
    let dir = setup_home("");
    let home = dir.path();
    std::fs::write(
        home.join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-5"}]}"#,
    )
    .unwrap();
    let (tid, shard) = add_task(home, "openai", "gpt-5");
    let raw = std::fs::read_to_string(&shard)
        .unwrap()
        .replace("gpt-5", "gpt-auth-model");
    std::fs::write(&shard, raw).unwrap();
    let routes = vec![mk_route("kimi", "k3.2-flash")];
    let info = ModelInfo::load_with_routes(home, &routes).unwrap();

    let summaries = list_tasks(home, Some(&info), &TaskFilter::default());
    let s = summaries.iter().find(|s| s.thread_id == tid).unwrap();
    assert_eq!(s.model.as_deref(), Some("gpt-auth-model"));
    assert_eq!(s.model_mismatch.as_deref(), Some("gpt-auth-model"));

    let unified = scan_all_with_options(home, &home.join("sessions"), &info, false);
    let u = unified.iter().find(|t| t.thread_id == tid).unwrap();
    assert_eq!(u.model_mismatch, s.model_mismatch);

    let scanned = scan_model_mismatches(&home.join("sessions"), &info);
    let sm = scanned.iter().find(|t| t.thread_id == tid).unwrap();
    assert_eq!(sm.model_mismatch, s.model_mismatch);
    assert_eq!(sm.current_model, s.model.clone().unwrap_or_default());
}

#[test]
fn s2review_raw_target_authority_other_not_noop_skipped() {
    let dir = setup_home("");
    let home = dir.path();
    // A：raw DB model == target，但分片权威 model == other -> 不得伪装成无需更改。
    let (t_a, shard_a) = add_task(home, "halcyon", "hcy-kimi/target-m");
    std::fs::write(
        &shard_a,
        std::fs::read_to_string(&shard_a)
            .unwrap()
            .replace("hcy-kimi/target-m", "hcy-kimi/other-m"),
    )
    .unwrap();
    // B：分片权威 == target，但 raw DB model != target -> 同样不满足双证据一致，不得 no-op。
    let (t_b, shard_b) = add_task(home, "halcyon", "hcy-kimi/other2-m");
    std::fs::write(
        &shard_b,
        std::fs::read_to_string(&shard_b)
            .unwrap()
            .replace("hcy-kimi/other2-m", "hcy-kimi/target-m"),
    )
    .unwrap();
    // C：两者都已等于 target -> 真正的双确认 no-op。
    let (t_c, _) = add_task(home, "halcyon", "hcy-kimi/target-m");

    let mut ar = AutoRepair::load(&home.join("data"));
    for tid in [&t_a, &t_b] {
        let report = ar
            .enqueue_provider_change(
                home,
                std::slice::from_ref(tid),
                "halcyon",
                "hcy-kimi/target-m",
            )
            .unwrap();
        assert_eq!(
            report.enqueued, 1,
            "有效值与 DB 证据不一致时不得 no-op 跳过（可入队后由执行复核）: {report:?}"
        );
        assert!(
            report
                .skipped
                .iter()
                .all(|s| !s.reason.contains("已是目标")),
            "{report:?}"
        );
        ar.queue.items.clear();
    }

    let report_c = ar
        .enqueue_provider_change(
            home,
            std::slice::from_ref(&t_c),
            "halcyon",
            "hcy-kimi/target-m",
        )
        .unwrap();
    assert_eq!(report_c.enqueued, 0);
    assert_eq!(report_c.skipped.len(), 1);
    assert!(
        report_c.skipped[0].reason.contains("已是目标"),
        "{report_c:?}"
    );
}

#[test]
fn s2review_null_db_provider_authority_valid_not_rejected_as_unknown() {
    let dir = setup_home("");
    let home = dir.path();
    let (tid, _) = add_task(home, "halcyon", "hcy-kimi/old-m");
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute(
        "UPDATE threads SET model_provider = NULL WHERE id = ?1",
        [&tid],
    )
    .unwrap();
    drop(db);

    let mut ar = AutoRepair::load(&home.join("data"));
    let report = ar
        .enqueue_provider_change(home, &[tid], "halcyon", "hcy-kimi/target-m")
        .unwrap();
    assert!(
        report
            .skipped
            .iter()
            .all(|s| !s.reason.contains("无法识别任务当前提供商")),
        "DB provider=NULL 但分片权威 provider 有效时不得报无法识别: {report:?}"
    );
    assert_eq!(
        report.enqueued, 1,
        "源 provider 应用已解析当前有效值: {report:?}"
    );
}
