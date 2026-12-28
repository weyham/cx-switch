//! 统一扫描与 writable-roots 修复测试。fixture 均为临时目录，不碰真实 `~/.codex`。

use std::collections::HashSet;
use std::io::Write;

use halcyon_core::rewrite::ModelInfo;
use halcyon_core::roots_repair::{repair_stale_roots, scan_stale_roots, RootAction};
use halcyon_core::unified_scan::scan_all_with_options;
use serde_json::json;
use tempfile::TempDir;

fn info(model: &str) -> ModelInfo {
    ModelInfo {
        default_model: model.to_string(),
        default_provider: "custom".to_string(),
        available_models: HashSet::from([model.to_string()]),
    }
}

/// 搭一个 codex_home：sessions/ + 全局状态 JSON + 项目目录。
fn fake_home(dir: &TempDir) -> std::path::PathBuf {
    let home = dir.path().join("codex-home");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "model_provider = \"custom\"\nmodel = \"shared\"\n\n[model_providers.custom]\nname = \"Custom\"\nbase_url = \"http://127.0.0.1:9999/v1\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
    )
    .unwrap();
    home
}

fn write_global_state(home: &std::path::Path, state: serde_json::Value) {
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
    if let Some(obj) = state.as_object() {
        for (key, val) in obj {
            conn.execute(
                "INSERT INTO settings (scope, key, value) VALUES ('global', ?1, ?2)",
                rusqlite::params![key, val.to_string()],
            )
            .unwrap();
        }
    }
}

fn write_rollout(home: &std::path::Path, name: &str, lines: &[serde_json::Value]) {
    let path = home.join("sessions").join(format!("rollout-{name}.jsonl"));
    let mut file = std::fs::File::create(&path).unwrap();
    for line in lines {
        writeln!(file, "{}", serde_json::to_string(line).unwrap()).unwrap();
    }
}

fn session_meta(thread_id: &str, model: &str) -> serde_json::Value {
    json!({
        "timestamp": "2026-10-04T00:00:00Z",
        "type": "session_meta",
        "payload": {
            "id": thread_id,
            "model_provider": "custom",
            "cwd": "F:\\Projects\\Weyham\\codex-responses-shim",
            "base_instructions": { "provenance": { "model": model } }
        }
    })
}

fn orphan_item() -> serde_json::Value {
    json!({
        "timestamp": "2026-10-04T00:00:05Z",
        "type": "response_item",
        "payload": {
            "type": "function_call_output",
            "name": "send_message_to_thread",
            "namespace": "codex_app",
            "output": "跨任务消息正文"
        }
    })
}

fn image_item(index: usize) -> serde_json::Value {
    json!({
        "timestamp": "2026-10-04T00:00:05Z",
        "type": "response_item",
        "payload": {
            "type": "function_call_output",
            "call_id": format!("view_image_{index}"),
            "output": [{
                "type": "input_image",
                "image_url": format!("data:image/png;base64,{}", "x".repeat(70 * 1024))
            }]
        }
    })
}

#[test]
fn stale_roots_scan_classifies_remap_and_remove() {
    let dir = TempDir::new().unwrap();
    let home = fake_home(&dir);
    let project_dir = dir.path().join("real-project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let existing = dir.path().join("still-there");
    std::fs::create_dir_all(&existing).unwrap();

    write_global_state(
        &home,
        json!({
            "local-projects": [
                { "id": "p1", "name": "real-project", "rootPaths": [project_dir.to_string_lossy()] }
            ],
            "thread-project-assignments": {
                "t-moved": { "projectKind": "local", "projectId": "p1" }
            },
            "thread-writable-roots": {
                "t-moved": ["F:\\gone\\old-project", existing.to_string_lossy()],
                "t-scratch": ["C:\\Users\\u\\.codex\\visualizations\\gone"]
            }
        }),
    );

    let reports = scan_stale_roots(&home);
    assert_eq!(reports.len(), 2);
    let moved = reports.iter().find(|r| r.thread_id == "t-moved").unwrap();
    assert_eq!(moved.stale.len(), 1, "存在的根不应报失效");
    assert_eq!(
        moved.stale[0].action,
        RootAction::Remap(vec![project_dir.to_string_lossy().to_string()])
    );
    let scratch = reports.iter().find(|r| r.thread_id == "t-scratch").unwrap();
    assert_eq!(scratch.stale[0].action, RootAction::Remove);
}

#[test]
fn stale_roots_repair_remaps_removes_and_preserves_valid() {
    let dir = TempDir::new().unwrap();
    let home = fake_home(&dir);
    let project_dir = dir.path().join("real-project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let existing = dir.path().join("still-there");
    std::fs::create_dir_all(&existing).unwrap();

    write_global_state(
        &home,
        json!({
            "local-projects": [
                { "id": "p1", "name": "real-project", "rootPaths": [project_dir.to_string_lossy()] }
            ],
            "thread-project-assignments": {
                "t-moved": { "projectKind": "local", "projectId": "p1" }
            },
            "thread-writable-roots": {
                "t-moved": ["F:\\gone\\old-project", existing.to_string_lossy()],
                "t-scratch": ["C:\\Users\\u\\.codex\\visualizations\\gone"]
            }
        }),
    );

    let (changed, backup) =
        repair_stale_roots(&home, &["t-moved".into(), "t-scratch".into()]).unwrap();
    assert_eq!(changed, 2);
    assert!(backup.is_file(), "应生成备份");

    let reports = scan_stale_roots(&home);
    assert!(reports.is_empty(), "修复后不应再有失效根: {reports:?}");

    let conn = rusqlite::Connection::open(home.join(".codex-global-state.sqlite")).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT value FROM settings WHERE scope = 'global' AND key = 'thread-writable-roots'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let wr: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let moved_roots = wr["t-moved"].as_array().unwrap();
    assert!(moved_roots
        .iter()
        .any(|r| r.as_str() == Some(project_dir.to_string_lossy().as_ref())));
    assert!(moved_roots
        .iter()
        .any(|r| r.as_str() == Some(existing.to_string_lossy().as_ref())));
    let scratch_roots = wr["t-scratch"].as_array().unwrap();
    assert!(scratch_roots.is_empty(), "scratch 失效根应被移除");
}

#[test]
fn unified_scan_includes_only_offline_issue_kinds() {
    let dir = TempDir::new().unwrap();
    let home = fake_home(&dir);
    // 线程 A：模型不匹配 + 坏条目
    write_rollout(
        &home,
        "a",
        &[
            session_meta("t-a", "deepseek-flash"),
            json!({
                "timestamp": "2026-10-04T00:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "thread_settings_applied",
                    "thread_id": "t-a",
                    "thread_settings": { "model": "deepseek-flash" }
                }
            }),
            orphan_item(),
            orphan_item(),
        ],
    );
    // 线程 B：只有目录失效
    write_rollout(&home, "b", &[session_meta("t-b", "glm-5.3")]);
    // 线程 C：只有实时出口保护覆盖的内容形态问题，不应进入离线扫描。
    write_rollout(&home, "c", &[session_meta("t-c", "glm-5.3"), orphan_item()]);
    // 线程 D：只有图片瘦身问题，仍应进入离线扫描（实时与离线是两条独立路径）。
    let mut image_lines = vec![session_meta("t-images", "glm-5.3")];
    image_lines.extend((0..6).map(image_item));
    write_rollout(&home, "images", &image_lines);
    // Guardian review 是 Codex 自动审查线程，即使模型字段过期也不应列入普通修复。
    let mut guardian = session_meta("t-guardian", "deepseek-flash");
    guardian["payload"]["thread_source"] = json!("guardian_review");
    write_rollout(
        &home,
        "guardian",
        &[
            guardian,
            json!({
                "timestamp": "2026-10-04T00:00:01Z",
                "type": "event_msg",
                "payload": {
                    "type": "thread_settings_applied",
                    "thread_id": "t-guardian",
                    "thread_settings": { "model": "deepseek-flash" }
                }
            }),
        ],
    );
    write_global_state(
        &home,
        json!({
            "thread-writable-roots": { "t-b": ["F:\\gone\\somewhere"] }
        }),
    );

    let tasks = scan_all_with_options(&home, &home.join("sessions"), &info("glm-5.3"), false);
    let a = tasks
        .iter()
        .find(|t| t.thread_id == "t-a")
        .expect("t-a 应在结果中");
    assert_eq!(a.model_mismatch.as_deref(), Some("deepseek-flash"));
    assert!(a.stale_roots.is_empty());
    let b = tasks
        .iter()
        .find(|t| t.thread_id == "t-b")
        .expect("t-b 应在结果中");
    assert_eq!(b.stale_roots.len(), 1);
    assert!(b.model_mismatch.is_none());
    assert!(
        !tasks.iter().any(|t| t.thread_id == "t-images"),
        "纯图片瘦身任务不再进入修复扫描结果"
    );
    assert_eq!(tasks.len(), 2, "仅保留真正待修复项");
    assert!(!tasks.iter().any(|t| t.thread_id == "t-c"));
    assert!(!tasks.iter().any(|t| t.thread_id == "t-guardian"));
}

#[test]
fn unified_scan_separates_provider_only_model_only_and_combined_issues() {
    let dir = TempDir::new().unwrap();
    let home = fake_home(&dir);
    let sessions = home.join("sessions");
    let mut target = info("shared");
    target.default_provider = "openai".into();
    for (tid, provider, model) in [
        ("valid", "legacy_unregistered", Some("shared")),
        ("missing", "legacy_unregistered", None),
        ("both", "legacy_unregistered", Some("retired")),
        ("model", "openai", Some("retired")),
    ] {
        write_rollout(
            &home,
            tid,
            &[
                session_meta(tid, "historical"),
                json!({
                    "timestamp":"2026-01-01T00:00:00Z", "type":"event_msg",
                    "payload":{"type":"thread_settings_applied","thread_settings":{
                        "model_provider_id":provider,"model":model
                    }}
                }),
            ],
        );
    }
    write_global_state(
        &home,
        json!({"thread-writable-roots":{"both":[home.join("missing-root")]}}),
    );
    let tasks = scan_all_with_options(&home, &sessions, &target, false);
    // 提供商差异不再视为待修复问题，也不应拿当前提供商目录误判跨提供商任务的模型不匹配。
    assert_eq!(tasks.len(), 2, "{tasks:?}");
    let get = |tid: &str| tasks.iter().find(|task| task.thread_id == tid).unwrap();
    assert!(!tasks.iter().any(|t| t.thread_id == "valid"));
    assert!(!tasks.iter().any(|t| t.thread_id == "missing"));
    let both = get("both");
    assert_eq!(
        both.provider_mismatch.as_deref(),
        Some("legacy_unregistered")
    );
    assert_eq!(both.provider_issue_kind.as_deref(), Some("missing"));
    assert!(
        both.model_mismatch.is_none(),
        "跨提供商任务不应误报模型不匹配"
    );
    assert_eq!(both.stale_roots.len(), 1);
    let model = serde_json::to_value(get("model")).unwrap();
    assert_eq!(model["modelMismatch"], "retired");
    assert!(model.get("providerMismatch").is_none());
}

#[test]
fn provider_conflicts_do_not_expose_guardian_threads() {
    let dir = TempDir::new().unwrap();
    let home = fake_home(&dir);
    let mut target = info("shared");
    target.default_provider = "openai".into();
    let mut meta = session_meta("guardian-meta", "shared");
    meta["payload"]["source"] = json!({"subagent":{"other":"guardian"}});
    write_rollout(&home, "guardian-meta", &[meta]);
    write_rollout(
        &home,
        "guardian-db",
        &[session_meta("guardian-db", "shared")],
    );
    let conn = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, thread_source TEXT, model_provider TEXT);
         INSERT INTO threads VALUES ('guardian-db','guardian_review','custom');",
    )
    .unwrap();
    drop(conn);
    let sessions = home.join("sessions");
    assert!(halcyon_core::model_repair::scan_model_mismatches(&sessions, &target).is_empty());
    assert!(scan_all_with_options(&home, &sessions, &target, false).is_empty());
}

/// ③ 血缘断链：子分片 history_base.end_byte_offset 越过父分片 EOF 或父分片缺失。
#[test]
fn lineage_break_detected_and_repair_clears_it() {
    let dir = TempDir::new().unwrap();
    let home = fake_home(&dir);
    let tid = "aaaa1111-0000-7000-8000-000000000000";
    let child_suffix = "bbbb2222-0000-7000-8000-000000000000";
    // 父分片（根）：两条小记录
    let parent_meta = json!({
        "timestamp": "2026-10-04T00:00:00Z",
        "ordinal": 1,
        "type": "session_meta",
        "payload": { "id": tid, "model_provider": "custom",
            "base_instructions": { "provenance": { "model": "m1" } } }
    });
    let r2 = json!({
        "timestamp": "2026-10-04T00:00:01Z",
        "ordinal": 2,
        "type": "response_item",
        "payload": { "type": "function_call_output", "call_id": "c1", "output": "ok" }
    });
    write_rollout(
        &home,
        &format!("2026-10-04T00-00-00-{tid}"),
        &[parent_meta, r2],
    );
    std::thread::sleep(std::time::Duration::from_millis(20));
    // 子分片：偏移远超父分片大小（断链）
    let child_meta = json!({
        "timestamp": "2026-10-04T01:00:00Z",
        "ordinal": 3,
        "type": "session_meta",
        "payload": { "id": tid, "model_provider": "custom",
            "history_base": { "thread_id": tid, "end_ordinal_exclusive": 2, "end_byte_offset": 999999 },
            "base_instructions": { "provenance": { "model": "m1" } } }
    });
    write_rollout(
        &home,
        &format!("2026-10-04T01-00-00-{tid}_{child_suffix}"),
        &[child_meta],
    );

    let sessions = home.join("sessions");
    let tasks = scan_all_with_options(&home, &sessions, &info("m1"), false);
    assert_eq!(tasks.len(), 1, "断链必须作为一个问题上报");
    assert_eq!(tasks[0].lineage_breaks.len(), 1);
    assert_eq!(tasks[0].lineage_breaks[0].reason, "offset-past-parent");

    // 修复后复扫清空
    let (fixed, errors) = halcyon_core::repair::repair_lineage_breaks(
        tid,
        &[sessions.clone(), home.join("archived_sessions")],
    );
    assert_eq!(errors.len(), 0, "{errors:?}");
    assert_eq!(fixed.len(), 1);
    let tasks = scan_all_with_options(&home, &sessions, &info("m1"), false);
    assert!(tasks.is_empty(), "回填后断链必须消失: {tasks:?}");
}

#[test]
fn lineage_parent_missing_is_not_actionable() {
    let dir = TempDir::new().unwrap();
    let home = fake_home(&dir);
    let tid = "aaaa3333-0000-7000-8000-000000000000";
    // 子分片指向不存在的父分片 id
    let child_meta = json!({
        "timestamp": "2026-10-04T01:00:00Z",
        "ordinal": 3,
        "type": "session_meta",
        "payload": { "id": tid, "model_provider": "custom",
            "history_base": { "thread_id": "00000000-0000-7000-8000-000000000000", "end_ordinal_exclusive": 2, "end_byte_offset": 10 },
            "base_instructions": { "provenance": { "model": "m1" } } }
    });
    write_rollout(
        &home,
        &format!("2026-10-04T01-00-00-{tid}_bbbb4444-0000-7000-8000-000000000000"),
        &[child_meta],
    );

    let sessions = home.join("sessions");
    let tasks = scan_all_with_options(&home, &sessions, &info("m1"), false);
    assert!(
        tasks.is_empty(),
        "父分片缺失没有可靠修复依据，不应挂为待修复"
    );
    // 直接调用底层修复仍然拒绝猜测偏移。
    let (fixed, errors) =
        halcyon_core::repair::repair_lineage_breaks(tid, std::slice::from_ref(&sessions));
    assert!(fixed.is_empty());
    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0].kind,
        halcyon_core::repair::LineageIssueKind::MissingParent
    );
    assert!(!errors[0].is_fatal());
}

#[test]
fn zst_shard_is_recognized_for_diagnostics_without_false_breaks_or_slim_count() {
    let dir = TempDir::new().unwrap();
    let home = fake_home(&dir);
    let tid = "aaaa6666-0000-7000-8000-000000000000";
    let meta = json!({
        "timestamp": "2026-10-04T00:00:00Z", "ordinal": 1, "type": "session_meta",
        "payload": { "id": tid, "model_provider": "custom", "cwd": "F:\\Projects\\Sample",
            "base_instructions": { "provenance": { "model": "m1" } } }
    });
    let mut raw = serde_json::to_vec(&meta).unwrap();
    raw.push(b'\n');
    // 写入足够多的重复图片，确保压缩后体积远小于解压后体积
    let big_img = "A".repeat(80 * 1024);
    for i in 0..7 {
        let line = json!({
            "timestamp": "2026-10-04T00:00:01Z",
            "ordinal": 2 + i,
            "type": "response_item",
            "payload": {
                "type": "function_call_output",
                "call_id": format!("img_{i}"),
                "output": [{"type": "input_image", "image_url": format!("data:image/png;base64,{big_img}")}]
            }
        });
        raw.extend_from_slice(&serde_json::to_vec(&line).unwrap());
        raw.push(b'\n');
    }
    let compressed = zstd::stream::encode_all(&raw[..], 3).unwrap();
    let sessions = home.join("sessions");
    let zst_path = sessions.join(format!("rollout-2026-10-04T00-00-00-{tid}.jsonl.zst"));
    std::fs::write(&zst_path, &compressed).unwrap();

    // 统一扫描应能读取 .zst 元数据，但不把不可原地改写的 .zst 图片计入可瘦身数
    let tasks = scan_all_with_options(&home, &sessions, &info("m1"), false);
    assert!(tasks.is_empty(), "压缩分片不应计入离线图片瘦身: {tasks:?}");

    // 直接扫描 .zst 应能正确诊断出图片输出数量
    let scan = halcyon_core::repair::scan_file(&zst_path);
    assert_eq!(scan.image_outputs, 7);
    // shard_ref_id 正确剥离 .jsonl.zst 双后缀
    assert_eq!(
        halcyon_core::repair::shard_ref_id(&zst_path).as_deref(),
        Some(tid)
    );
}

#[test]
fn intact_lineage_not_flagged() {
    let dir = TempDir::new().unwrap();
    let home = fake_home(&dir);
    let tid = "aaaa5555-0000-7000-8000-000000000000";
    let meta1 = json!({
        "timestamp": "2026-10-04T00:00:00Z", "ordinal": 1, "type": "session_meta",
        "payload": { "id": tid, "model_provider": "custom",
            "base_instructions": { "provenance": { "model": "m1" } } }
    });
    write_rollout(&home, &format!("2026-10-04T00-00-00-{tid}"), &[meta1]);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let parent_size = std::fs::metadata(
        home.join("sessions")
            .join(format!("rollout-2026-10-04T00-00-00-{tid}.jsonl")),
    )
    .unwrap()
    .len();
    let child_meta = json!({
        "timestamp": "2026-10-04T01:00:00Z", "ordinal": 2, "type": "session_meta",
        "payload": { "id": tid, "model_provider": "custom",
            "history_base": { "thread_id": tid, "end_ordinal_exclusive": 1, "end_byte_offset": parent_size },
            "base_instructions": { "provenance": { "model": "m1" } } }
    });
    write_rollout(
        &home,
        &format!("2026-10-04T01-00-00-{tid}_bbbb6666-0000-7000-8000-000000000000"),
        &[child_meta],
    );

    let sessions = home.join("sessions");
    let tasks = scan_all_with_options(&home, &sessions, &info("m1"), false);
    assert!(tasks.is_empty(), "完好链路不得上报: {tasks:?}");
}

/// cwd → 项目名必须同时认 Windows 与 POSIX 分隔符：
/// rollout 里的 cwd 是写入端平台的写法，跨平台读取时不能只按宿主语义切分
/// （2026-10-07 macOS CI 实测：把整条 `F:\\Projects\\X` 当成了项目名）。
#[test]
fn project_name_from_cwd_handles_both_separators() {
    use halcyon_core::unified_scan::project_name_from_cwd;
    assert_eq!(
        project_name_from_cwd("F:\\Projects\\Weyham\\codex-responses-shim").as_deref(),
        Some("codex-responses-shim")
    );
    assert_eq!(
        project_name_from_cwd("/Users/me/projects/halcyon").as_deref(),
        Some("halcyon")
    );
    // 尾部分隔符不应产生空名
    assert_eq!(
        project_name_from_cwd("F:\\Projects\\X\\").as_deref(),
        Some("X")
    );
    assert_eq!(project_name_from_cwd(""), None);
}

#[test]
fn zst_archived_and_guardian_review_scope() {
    use halcyon_core::unified_scan::scan_all_with_options;

    let dir = TempDir::new().unwrap();
    let home = fake_home(&dir);
    let sessions = home.join("sessions");
    let archived_dir = home.join("archived_sessions");
    std::fs::create_dir_all(&archived_dir).unwrap();

    let mut target = info("new-model");
    target.default_provider = "halcyon".into();

    let make_zst_lines = |tid: &str, model: &str, provider: &str, guardian: bool| -> Vec<u8> {
        let mut meta = session_meta(tid, model);
        meta["payload"]["model_provider"] = json!(provider);
        if guardian {
            meta["payload"]["thread_source"] = json!("guardian_review");
        }
        let evt = json!({
            "timestamp": "2026-10-04T00:00:01Z",
            "type": "event_msg",
            "payload": {
                "type": "thread_settings_applied",
                "thread_id": tid,
                "thread_settings": { "model": model, "model_provider_id": provider }
            }
        });
        let raw = format!("{meta}\n{evt}\n");
        zstd::stream::encode_all(raw.as_bytes(), 3).unwrap()
    };

    let owned_id = "11111111-0000-7000-8000-000000000001";
    let unowned_id = "22222222-0000-7000-8000-000000000002";
    let arch_id = "33333333-0000-7000-8000-000000000003";
    let guard_id = "44444444-0000-7000-8000-000000000004";

    std::fs::write(
        sessions.join(format!("rollout-{owned_id}.jsonl.zst")),
        make_zst_lines(owned_id, "old-model", "halcyon", false),
    )
    .unwrap();
    std::fs::write(
        sessions.join(format!("rollout-{unowned_id}.jsonl.zst")),
        make_zst_lines(unowned_id, "old-model", "halcyon", false),
    )
    .unwrap();
    std::fs::write(
        archived_dir.join(format!("rollout-{arch_id}.jsonl.zst")),
        make_zst_lines(arch_id, "old-model", "halcyon", false),
    )
    .unwrap();
    std::fs::write(
        archived_dir.join(format!("rollout-{guard_id}.jsonl.zst")),
        make_zst_lines(guard_id, "old-model", "halcyon", true),
    )
    .unwrap();

    write_global_state(
        &home,
        json!({
            "local-projects": [{"id": "p1", "name": "Demo", "rootPaths": []}],
            "thread-project-assignments": { owned_id: { "projectId": "p1" } }
        }),
    );

    // 默认不含归档：仅扫描出 2 个活跃 .jsonl.zst 任务
    let active_only = scan_all_with_options(&home, &sessions, &target, false);
    assert_eq!(active_only.len(), 2);
    assert!(active_only.iter().any(|t| t.thread_id == owned_id));
    assert!(active_only.iter().any(|t| t.thread_id == unowned_id));
    assert!(!active_only.iter().any(|t| t.thread_id == arch_id));

    // 开启含归档：多出归档任务（标记 archived=true、can_migrate=false），仍排除 guardian_review
    let with_archived = scan_all_with_options(&home, &sessions, &target, true);
    assert_eq!(with_archived.len(), 3);
    let arch = with_archived
        .iter()
        .find(|t| t.thread_id == arch_id)
        .expect("归档 .jsonl.zst 任务应在结果中");
    assert!(arch.archived);
    assert!(!arch.can_migrate);
    assert!(!with_archived.iter().any(|t| t.thread_id == guard_id));
}
