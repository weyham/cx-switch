//! 任务中心单元测试（自根模块内联 `mod tests` 纯移动，逻辑与夹具不变）。

use super::export::{export_tasks_report_csv, export_tasks_report_json};
use super::index::{
    reset_test_shard_meta_scans, resolve_latest_checkpoint_complex, scan_shard_metadata,
    shard_line_markers, test_shard_meta_scans,
};
use super::query::{
    collect_thread_shard_paths, index_shard_paths_by_owner, list_tasks, matches_filter,
};
use super::*;
use crate::model_repair::GUARDIAN_REVIEW_SOURCE;
use crate::rewrite::ModelInfo;
use crate::test_util::TempWorkDir;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

fn make_synthetic_env() -> (TempWorkDir, String, String, String, String, ModelInfo) {
    let dir = TempWorkDir::new("task-center");
    let sessions = dir.join("sessions");
    let archived = dir.join("archived_sessions");
    let valid_cwd = dir.join("workspace-demo");
    fs::create_dir_all(&sessions).unwrap();
    fs::create_dir_all(&archived).unwrap();
    fs::create_dir_all(&valid_cwd).unwrap();
    fs::write(
        dir.join("config.toml"),
        "model_provider = \"halcyon\"\nmodel = \"hcy-demo/m1\"\n\n[model_providers.halcyon]\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
    )
    .unwrap();

    let id_normal = uuid::Uuid::new_v4().to_string();
    let id_complex = uuid::Uuid::new_v4().to_string();
    let id_archived = uuid::Uuid::new_v4().to_string();
    let id_guardian = uuid::Uuid::new_v4().to_string();
    let id_child = uuid::Uuid::new_v4().to_string();

    // 正常任务分片（被子任务引用）
    let p_normal = sessions.join(format!("rollout-2026-01-01T00-00-00-{id_normal}.jsonl"));
    let normal_meta = json!({
        "type": "session_meta",
        "payload": { "id": id_normal, "cwd": valid_cwd.to_string_lossy() }
    });
    let normal_body = json!({
        "type": "response_item",
        "payload": { "type": "message", "role": "user", "content": [{"text": "SECRET_BODY_DO_NOT_EXPORT"}] }
    });
    let normal_bytes = format!("{normal_meta}\n{normal_body}\n");
    fs::write(&p_normal, &normal_bytes).unwrap();

    // 子任务分片（history_base 指向 normal）
    let p_child = sessions.join(format!("rollout-2026-01-01T00-01-00-{id_child}.jsonl"));
    let child_meta = json!({
        "type": "session_meta",
        "payload": {
            "id": id_child,
            "cwd": valid_cwd.to_string_lossy(),
            "history_base": { "thread_id": id_normal, "end_byte_offset": normal_bytes.len() }
        }
    });
    let child_bytes = format!("{child_meta}\n");
    fs::write(&p_child, &child_bytes).unwrap();

    // 同线程续写分片（history_base 指向同 thread_id 的根分片，不应误标 is_parent_of_others）
    let p_child_cont = sessions.join(format!("rollout-2026-01-01T00-02-00-{id_child}_cont.jsonl"));
    let child_cont_meta = json!({
        "type": "session_meta",
        "payload": {
            "id": id_child,
            "cwd": valid_cwd.to_string_lossy(),
            "history_base": { "thread_id": id_child, "end_byte_offset": child_bytes.len() }
        }
    });
    fs::write(&p_child_cont, format!("{child_cont_meta}\n")).unwrap();

    // 含复杂检查点的压缩分片（.jsonl.zst）
    let p_complex = sessions.join(format!(
        "rollout-2026-01-01T00-03-00-{id_complex}.jsonl.zst"
    ));
    let complex_plain = format!(
        "{}\n{}\n",
        json!({"type": "session_meta", "payload": {"id": id_complex, "cwd": valid_cwd.to_string_lossy()}}),
        json!({"type": "compacted", "payload": {"retained_context": {"x": 1}}})
    );
    let complex_zst = zstd::stream::encode_all(complex_plain.as_bytes(), 1).unwrap();
    fs::write(&p_complex, complex_zst).unwrap();

    // 已归档分片
    let p_archived = archived.join(format!("rollout-2026-01-01T00-04-00-{id_archived}.jsonl"));
    fs::write(
        &p_archived,
        format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"id": id_archived, "cwd": valid_cwd.to_string_lossy()}})
        ),
    )
    .unwrap();

    // 自动审查分片
    let p_guardian = sessions.join(format!("rollout-2026-01-01T00-05-00-{id_guardian}.jsonl"));
    fs::write(
        &p_guardian,
        format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"id": id_guardian, "thread_source": GUARDIAN_REVIEW_SOURCE}})
        ),
    )
    .unwrap();

    // state_5.sqlite
    let conn = Connection::open(dir.join("state_5.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT);
         INSERT INTO projects VALUES ('p1', 'demo-project');
         CREATE TABLE threads (
            id TEXT PRIMARY KEY,
            title TEXT,
            name TEXT,
            project_id TEXT,
            cwd TEXT,
            model_provider TEXT,
            model TEXT,
            reasoning_effort TEXT,
            thread_source TEXT,
            archived INTEGER,
            created_at INTEGER,
            updated_at INTEGER,
            rollout_path TEXT
         );",
    )
    .unwrap();
    let insert = |id: &str,
                  name: &str,
                  provider: &str,
                  model: &str,
                  source: Option<&str>,
                  archived_flag: i32,
                  updated: i64,
                  rpath: &str| {
        conn.execute(
            "INSERT INTO threads VALUES (?1,?2,?2,'p1',?3,?4,?5,'high',?6,?7,?8,?8,?9)",
            rusqlite::params![
                id,
                name,
                valid_cwd.to_string_lossy().to_string(),
                provider,
                model,
                source,
                archived_flag,
                updated,
                rpath
            ],
        )
        .unwrap();
    };
    insert(
        &id_normal,
        "普通任务",
        "openai",
        "gpt-5",
        None,
        0,
        1000,
        &format!("sessions/rollout-2026-01-01T00-00-00-{id_normal}.jsonl"),
    );
    insert(
        &id_complex,
        "复杂检查点任务",
        "openai",
        "gpt-5",
        None,
        0,
        900,
        &format!("sessions/rollout-2026-01-01T00-03-00-{id_complex}.jsonl.zst"),
    );
    insert(
        &id_child,
        "子任务",
        "halcyon",
        "hcy-demo/m1",
        Some("subagent"),
        0,
        800,
        &format!("sessions/rollout-2026-01-01T00-02-00-{id_child}_cont.jsonl"),
    );
    insert(
        &id_archived,
        "已归档任务",
        "openai",
        "gpt-5",
        None,
        1,
        700,
        &format!("archived_sessions/rollout-2026-01-01T00-04-00-{id_archived}.jsonl"),
    );
    insert(
        &id_guardian,
        "自动审查任务",
        "openai",
        "gpt-5",
        Some(GUARDIAN_REVIEW_SOURCE),
        0,
        600,
        &format!("sessions/rollout-2026-01-01T00-05-00-{id_guardian}.jsonl"),
    );

    let info = ModelInfo {
        default_provider: "halcyon".to_string(),
        default_model: "hcy-demo/m1".to_string(),
        available_models: ["hcy-demo/m1".to_string()].into_iter().collect(),
    };
    (dir, id_normal, id_complex, id_archived, id_guardian, info)
}

#[test]
fn inventory_filters_and_detects_parent_and_complex_checkpoint() {
    let (dir, id_normal, id_complex, id_archived, id_guardian, info) = make_synthetic_env();
    let default_list = list_tasks(&dir, Some(&info), &TaskFilter::default());
    let ids: Vec<&str> = default_list.iter().map(|t| t.thread_id.as_str()).collect();
    assert!(ids.contains(&id_normal.as_str()));
    assert!(ids.contains(&id_complex.as_str()));
    assert!(!ids.contains(&id_archived.as_str()), "默认排除归档任务");
    assert!(!ids.contains(&id_guardian.as_str()), "默认排除自动审查任务");

    let normal = default_list
        .iter()
        .find(|t| t.thread_id == id_normal)
        .unwrap();
    assert!(
        normal.is_parent_of_others,
        "应识别被子任务 history_base 引用"
    );
    assert!(normal.can_migrate);
    assert_eq!(normal.migrate_block_reason, None);
    assert_eq!(normal.project.as_deref(), Some("demo-project"));

    let child = default_list
        .iter()
        .find(|t| t.source == "subagent")
        .unwrap();
    assert!(
        !child.is_parent_of_others,
        "同线程续写分片不应误标为被其他任务引用"
    );

    let complex = default_list
        .iter()
        .find(|t| t.thread_id == id_complex)
        .unwrap();
    assert!(complex.has_complex_checkpoint);
    assert_eq!(complex.shard_format, ".jsonl.zst");
    assert!(!complex.can_migrate);
    assert!(complex
        .migrate_block_reason
        .as_deref()
        .is_some_and(|r| r.contains("复杂检查点")));

    // 显式开启归档与自动审查过滤后可见
    let all = list_tasks(
        &dir,
        Some(&info),
        &TaskFilter {
            include_archived: true,
            include_guardian_review: true,
            ..Default::default()
        },
    );
    assert!(all.iter().any(|t| t.thread_id == id_archived));
    assert!(all.iter().any(|t| t.thread_id == id_guardian));
}

#[test]
fn backup_thread_shards_verifies_sha256_and_rejects_escape() {
    let (dir, id_normal, ..) = make_synthetic_env();
    let data_dir = dir.join("cxs-data");
    let shards = collect_thread_shard_paths(&dir, &id_normal).unwrap();
    assert_eq!(shards.len(), 1);
    let backup_dir = backup_thread_shards(&data_dir, &dir, &id_normal, &shards).unwrap();
    assert!(backup_dir.join("manifest.json").is_file());
    let manifest: Value =
        serde_json::from_slice(&fs::read(backup_dir.join("manifest.json")).unwrap()).unwrap();
    let expected_hash = sha256_file(&shards[0]).unwrap();
    assert_eq!(
        manifest["files"][0]["sha256"].as_str(),
        Some(expected_hash.as_str())
    );

    // 缺失文件或会话目录外文件必须返回 Err
    assert!(backup_thread_shards(&data_dir, &dir, &id_normal, &[]).is_err());
    let outside = dir.join("outside.jsonl");
    fs::write(&outside, "x").unwrap();
    assert!(backup_thread_shards(&data_dir, &dir, &id_normal, &[outside]).is_err());
}

#[test]
fn exports_are_redacted_and_omit_message_bodies_and_host_paths() {
    let (dir, _id_normal, _id_complex, _id_archived, _id_guardian, info) = make_synthetic_env();
    let tasks = list_tasks(&dir, Some(&info), &TaskFilter::default());
    let json_out = export_tasks_report_json(&tasks).unwrap();
    let csv_out = export_tasks_report_csv(&tasks);
    let host_prefix = dir.to_string_lossy().to_string();
    assert!(!json_out.contains("SECRET_BODY_DO_NOT_EXPORT"));
    assert!(!csv_out.contains("SECRET_BODY_DO_NOT_EXPORT"));
    assert!(!json_out.contains(&host_prefix));
    assert!(!csv_out.contains(&host_prefix));
    assert!(json_out.contains("<DIR>/workspace-demo"));
    assert!(csv_out.contains("<DIR>/workspace-demo"));
}

#[test]
fn latest_checkpoint_complex_follows_active_then_ancestors_with_cycle_guard() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    fs::create_dir_all(&sessions).unwrap();

    let write_shard = |name: &str, lines: &[Value]| -> PathBuf {
        let p = sessions.join(name);
        let mut body = String::new();
        for line in lines {
            body.push_str(&serde_json::to_string(line).unwrap());
            body.push('\n');
        }
        fs::write(&p, body).unwrap();
        p
    };

    let meta = |id: &str, base: Option<(&str, u64, Option<u64>)>| {
        let mut payload = json!({ "id": id, "cwd": "/workspace/demo" });
        if let Some((parent_ref, off, ord)) = base {
            let mut hb = json!({
                "thread_id": parent_ref,
                "end_byte_offset": off
            });
            if let Some(end_ord) = ord {
                hb["end_ordinal_exclusive"] = json!(end_ord);
            }
            payload["history_base"] = hb;
        }
        json!({ "type": "session_meta", "payload": payload })
    };
    let complex_cp =
        json!({ "type": "compacted", "payload": { "message": "", "retained_context": {"k": 1} } });
    let clean_cp = json!({ "type": "compacted", "payload": { "message": "" } });

    // 1. 活动分片早期复杂 → 后续干净 = false
    let s1 = scan_shard_metadata(
        &write_shard(
            "rollout-2026-01-01T00-00-01-t1.jsonl",
            &[meta("t1", None), complex_cp.clone(), clean_cp.clone()],
        ),
        false,
    )
    .unwrap();
    assert_eq!(s1.latest_checkpoint_complex, Some(false));
    assert!(!resolve_latest_checkpoint_complex(
        Some(&s1),
        "t1",
        &HashMap::new(),
        &HashMap::new()
    ));

    // 2. 祖先复杂 → 活动分片有干净检查点 = false
    let parent_c_path = write_shard(
        "rollout-2026-01-01T00-00-02-parentc.jsonl",
        &[meta("parentc", None), complex_cp.clone()],
    );
    let parent_c_len = fs::metadata(&parent_c_path).unwrap().len();
    let parent_c = scan_shard_metadata(&parent_c_path, false).unwrap();
    let child_clean = scan_shard_metadata(
        &write_shard(
            "rollout-2026-01-01T00-00-03-parentc_clean.jsonl",
            &[
                meta("parentc", Some(("parentc", parent_c_len, None))),
                clean_cp.clone(),
            ],
        ),
        false,
    )
    .unwrap();
    let mut by_ref = HashMap::new();
    by_ref.insert("parentc".to_string(), &parent_c);
    assert!(!resolve_latest_checkpoint_complex(
        Some(&child_clean),
        "parentc",
        &by_ref,
        &HashMap::new()
    ));

    // 3. 祖先在分叉点前复杂 → 活动分片无检查点 = true
    let child_empty = scan_shard_metadata(
        &write_shard(
            "rollout-2026-01-01T00-00-04-parentc_empty.jsonl",
            &[meta("parentc", Some(("parentc", parent_c_len, None)))],
        ),
        false,
    )
    .unwrap();
    assert_eq!(child_empty.latest_checkpoint_complex, None);
    assert!(resolve_latest_checkpoint_complex(
        Some(&child_empty),
        "parentc",
        &by_ref,
        &HashMap::new()
    ));

    // 4. 活动分片最新仍复杂 = true
    assert!(resolve_latest_checkpoint_complex(
        Some(&parent_c),
        "parentc",
        &HashMap::new(),
        &HashMap::new()
    ));

    // 5. history_base 成环不死循环
    let cyc_a = scan_shard_metadata(
        &write_shard(
            "rollout-2026-01-01T00-00-05-cyca.jsonl",
            &[meta("cyca", Some(("cycb", 1024, None)))],
        ),
        false,
    )
    .unwrap();
    let cyc_b = scan_shard_metadata(
        &write_shard(
            "rollout-2026-01-01T00-00-06-cycb.jsonl",
            &[meta("cycb", Some(("cyca", 1024, None)))],
        ),
        false,
    )
    .unwrap();
    let mut cyc_map = HashMap::new();
    cyc_map.insert("cyca".to_string(), &cyc_a);
    cyc_map.insert("cycb".to_string(), &cyc_b);
    assert!(!resolve_latest_checkpoint_complex(
        Some(&cyc_a),
        "cyca",
        &cyc_map,
        &HashMap::new()
    ));

    // 6. 父分片分叉点之前干净、之后才出现复杂检查点 → 子任务为 false；
    //    分叉点包含复杂检查点 → true；非法偏移（0）保守返回 true。
    let line0 = format!("{}\n", serde_json::to_string(&meta("forkp", None)).unwrap());
    let line1 = format!(
        "{}\n",
        serde_json::to_string(&json!({
            "type": "compacted",
            "ordinal": 2280,
            "payload": { "message": "" }
        }))
        .unwrap()
    );
    let line2 = format!(
        "{}\n",
        serde_json::to_string(&json!({
            "type": "compacted",
            "ordinal": 2296,
            "payload": { "message": "", "retained_context": {"k": 1} }
        }))
        .unwrap()
    );
    let fork_parent_path = sessions.join("rollout-2026-01-01T00-00-07-forkp.jsonl");
    fs::write(&fork_parent_path, format!("{line0}{line1}{line2}")).unwrap();
    let before_complex_off = (line0.len() + line1.len()) as u64;
    let after_complex_off = (line0.len() + line1.len() + line2.len()) as u64;
    let fork_parent = scan_shard_metadata(&fork_parent_path, false).unwrap();
    assert_eq!(fork_parent.latest_checkpoint_complex, Some(true));
    let mut fork_map = HashMap::new();
    fork_map.insert("forkp".to_string(), &fork_parent);

    // 按字节偏移截止在复杂记录之前
    let child_before_bytes = scan_shard_metadata(
        &write_shard(
            "rollout-2026-01-01T00-00-08-forkp_before.jsonl",
            &[meta(
                "forkp",
                Some(("forkp", before_complex_off, Some(2290))),
            )],
        ),
        false,
    )
    .unwrap();
    assert!(!resolve_latest_checkpoint_complex(
        Some(&child_before_bytes),
        "forkp",
        &fork_map,
        &HashMap::new()
    ));

    // 即使字节偏移覆盖了整文件，ordinal >= 2290 仍截断
    let child_before_ord = scan_shard_metadata(
        &write_shard(
            "rollout-2026-01-01T00-00-09-forkp_ord.jsonl",
            &[meta(
                "forkp",
                Some(("forkp", after_complex_off, Some(2290))),
            )],
        ),
        false,
    )
    .unwrap();
    assert!(!resolve_latest_checkpoint_complex(
        Some(&child_before_ord),
        "forkp",
        &fork_map,
        &HashMap::new()
    ));

    // 分叉点在复杂检查点之后 → 应为 true
    let child_after = scan_shard_metadata(
        &write_shard(
            "rollout-2026-01-01T00-00-10-forkp_after.jsonl",
            &[meta(
                "forkp",
                Some(("forkp", after_complex_off, Some(2300))),
            )],
        ),
        false,
    )
    .unwrap();
    assert!(resolve_latest_checkpoint_complex(
        Some(&child_after),
        "forkp",
        &fork_map,
        &HashMap::new()
    ));

    // 非法截止偏移 0 → 保守返回 true
    let child_bad = scan_shard_metadata(
        &write_shard(
            "rollout-2026-01-01T00-00-11-forkp_bad.jsonl",
            &[meta("forkp", Some(("forkp", 0, None)))],
        ),
        false,
    )
    .unwrap();
    assert!(resolve_latest_checkpoint_complex(
        Some(&child_bad),
        "forkp",
        &fork_map,
        &HashMap::new()
    ));

    // 7. 复用 migration_history::is_unsupported_checkpoint_payload：已知结构为 false，未知键为 true。
    let known_cp = json!({
        "type": "compacted",
        "payload": {
            "message": "",
            "retained_context": { "user_messages": [], "next_order": 1 },
            "guardian_history": [{ "type": "message", "role": "user", "content": [] }],
            "resume_metadata": { "multi_agent_version": 2, "dynamic_tools": [] }
        }
    });
    let s_known = scan_shard_metadata(
        &write_shard(
            "rollout-2026-01-01T00-00-12-known.jsonl",
            &[meta("known", None), known_cp],
        ),
        false,
    )
    .unwrap();
    assert_eq!(s_known.latest_checkpoint_complex, Some(false));
    assert!(!resolve_latest_checkpoint_complex(
        Some(&s_known),
        "known",
        &HashMap::new(),
        &HashMap::new()
    ));
}

#[test]
fn task_filter_status_matches_healthy_needs_repair_and_complex() {
    let (dir, id_normal, id_complex, .., info) = make_synthetic_env();
    let healthy = list_tasks(
        &dir,
        Some(&info),
        &TaskFilter {
            status: Some("healthy".to_string()),
            ..Default::default()
        },
    );
    assert!(healthy.iter().any(|t| t.thread_id == id_normal));
    assert!(!healthy.iter().any(|t| t.thread_id == id_complex));

    let complex = list_tasks(
        &dir,
        Some(&info),
        &TaskFilter {
            status: Some("complex".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(complex.len(), 1);
    assert_eq!(complex[0].thread_id, id_complex);

    let needs_repair = list_tasks(
        &dir,
        Some(&info),
        &TaskFilter {
            status: Some("needs_repair".to_string()),
            ..Default::default()
        },
    );
    assert!(!needs_repair.iter().any(|t| t.thread_id == id_normal));
    assert!(!needs_repair.iter().any(|t| t.thread_id == id_complex));

    // 验证 has_images 筛选与 needs_repair / healthy 解耦。
    let mut pure_img = TaskSummary {
        thread_id: "img-only".to_string(),
        title: None,
        project: None,
        project_source: None,
        parent_thread_id: None,
        cwd: None,
        cwd_exists: None,
        model_provider: Some("openai".to_string()),
        model: Some("gpt-5".to_string()),
        reasoning_effort: None,
        source: "normal".to_string(),
        archived: false,
        created_at: None,
        updated_at: None,
        rollout_path: None,
        shard_format: ".jsonl".to_string(),
        shard_count: 1,
        total_bytes: 1024,
        has_complex_checkpoint: false,
        provider_mismatch: None,
        model_mismatch: None,
        provider_issue_kind: None,
        can_migrate: false,
        migrate_block_reason: None,
        stale_roots_count: 0,
        lineage_breaks_count: 0,
        oversized_images: 2,
        is_parent_of_others: false,
        recent_key_label: None,
    };
    let json_none = serde_json::to_value(&pure_img).unwrap();
    assert!(json_none.get("recentKeyLabel").is_none());
    let back: TaskSummary = serde_json::from_value(json_none).unwrap();
    assert_eq!(back.recent_key_label, None);
    pure_img.recent_key_label = Some("备用 Key".to_string());
    let json_some = serde_json::to_value(&pure_img).unwrap();
    assert_eq!(json_some["recentKeyLabel"], "备用 Key");
    assert!(json_some.get("recent_key_label").is_none());
    let back_some: TaskSummary = serde_json::from_value(json_some).unwrap();
    assert_eq!(back_some.recent_key_label.as_deref(), Some("备用 Key"));
    pure_img.recent_key_label = None;
    assert!(matches_filter(
        &pure_img,
        &TaskFilter {
            status: Some("has_images".to_string()),
            ..Default::default()
        }
    ));
    assert!(matches_filter(
        &pure_img,
        &TaskFilter {
            status: Some("healthy".to_string()),
            ..Default::default()
        }
    ));
    assert!(!matches_filter(
        &pure_img,
        &TaskFilter {
            status: Some("needs_repair".to_string()),
            ..Default::default()
        }
    ));
    pure_img.oversized_images = 0;
    assert!(!matches_filter(
        &pure_img,
        &TaskFilter {
            status: Some("has_images".to_string()),
            ..Default::default()
        }
    ));
}

#[test]
fn first_line_strict_limit_distinguishes_boundary_oversize_and_unreadable() {
    use crate::repair::FirstLineReadError;
    let dir = tempfile::tempdir().unwrap();
    // 恰好上限 + 换行：内容长度 == limit → 允许。
    let exact = dir.path().join("exact.jsonl");
    std::fs::write(&exact, format!("{}\nsecond\n", "a".repeat(64))).unwrap();
    assert_eq!(
        crate::repair::read_shard_first_line_strict_limit(&exact, 64).unwrap(),
        "a".repeat(64)
    );
    // 超出 1 字节且无换行：TooLong，绝不截断返回前 64 字节。
    let over = dir.path().join("over.jsonl");
    std::fs::write(&over, format!("{}\nsecond\n", "a".repeat(65))).unwrap();
    assert_eq!(
        crate::repair::read_shard_first_line_strict_limit(&over, 64),
        Err(FirstLineReadError::TooLong)
    );
    // 空文件 / 不存在：Unreadable，不是 TooLong。
    let empty = dir.path().join("empty.jsonl");
    std::fs::write(&empty, b"").unwrap();
    assert_eq!(
        crate::repair::read_shard_first_line_strict_limit(&empty, 64),
        Err(FirstLineReadError::Unreadable)
    );
    assert_eq!(
        crate::repair::read_shard_first_line_strict_limit(&dir.path().join("missing.jsonl"), 64),
        Err(FirstLineReadError::Unreadable)
    );
    // 压缩分片同样受解压字节有界限制：超限 TooLong，不无限解压。
    let zst = dir.path().join("over.jsonl.zst");
    let raw = format!("{}\nsecond\n", "z".repeat(200));
    std::fs::write(&zst, zstd::stream::encode_all(raw.as_bytes(), 3).unwrap()).unwrap();
    assert_eq!(
        crate::repair::read_shard_first_line_strict_limit(&zst, 64),
        Err(FirstLineReadError::TooLong)
    );
    assert_eq!(
        crate::repair::read_shard_first_line_strict_limit(&zst, 256).unwrap(),
        "z".repeat(200)
    );
}

#[test]
fn p1e_active_shard_selection_consistent_across_list_detail_and_scan() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "model_provider = \"openai\"\nmodel = \"gpt-5\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
    )
    .unwrap();
    std::fs::write(
        home.join("models_cache.json"),
        r#"{"models":[{"slug":"gpt-5"}]}"#,
    )
    .unwrap();
    let tid = "11111111-2222-4333-8444-555555555555";
    let shard_a = sessions.join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
    let shard_b = sessions.join(format!("rollout-2026-01-02T00-00-00-{tid}_b.jsonl"));

    let write_shard = |path: &Path, model: &str, pad_lines: usize| {
        let mut body = String::new();
        body.push_str(
            &serde_json::json!({"type":"session_meta","payload":{"id":tid,"model_provider":"halcyon","cwd":home}})
                .to_string(),
        );
        body.push('\n');
        body.push_str(
            &serde_json::json!({
                "timestamp":"2026-01-01T00:00:01Z",
                "type":"event_msg",
                "payload":{"type":"thread_settings_applied","thread_id":tid,"thread_settings":{"model":model,"model_provider_id":"halcyon"}}
            })
            .to_string(),
        );
        body.push('\n');
        for _ in 0..pad_lines {
            body.push_str(r#"{"type":"event_msg","payload":{"type":"noop","pad":"xxxxxxxxxxxxxxxxxxxxxxxx"}}"#);
            body.push('\n');
        }
        std::fs::write(path, body).unwrap();
    };
    let set_mtime = |path: &Path, secs_offset: i64| {
        let d = std::time::Duration::from_secs(secs_offset.unsigned_abs());
        let now = std::time::SystemTime::now();
        let target = if secs_offset >= 0 { now + d } else { now - d };
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(target)
            .unwrap();
    };
    // A：字节更大但更旧；B：字节更小但 mtime 更新。
    write_shard(&shard_a, "hcy-kimi/old-m", 120);
    write_shard(&shard_b, "hcy-glm/new-m", 0);
    set_mtime(&shard_a, -300);
    set_mtime(&shard_b, -60);
    assert!(
        std::fs::metadata(&shard_a).unwrap().len() > std::fs::metadata(&shard_b).unwrap().len() * 3
    );

    let conn = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    conn.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, model TEXT, rollout_path TEXT);")
        .unwrap();
    conn.execute(
        "INSERT INTO threads (id, model_provider, model, rollout_path) VALUES (?1, 'halcyon', 'hcy-kimi/old-m', 'sessions/missing-rollout.jsonl')",
        [tid],
    )
    .unwrap();
    drop(conn);

    let info = ModelInfo::load_with_routes(home, &[]).unwrap();
    let assert_all_interfaces = |expected_model: &str, case_label: &str| {
        let list = list_tasks(
            home,
            Some(&info),
            &crate::task_center::TaskFilter::default(),
        );
        let s = list.iter().find(|t| t.thread_id == tid).unwrap();
        assert_eq!(
            s.model.as_deref(),
            Some(expected_model),
            "list_tasks 当前 model 不符（{case_label}）: {s:?}"
        );
        assert_eq!(s.model_provider.as_deref(), Some("halcyon"));
        let detail = crate::task_center::get_task_detail(home, Some(&info), tid).unwrap();
        assert_eq!(
            detail.summary.model.as_deref(),
            Some(expected_model),
            "get_task_detail 当前 model 不符（{case_label}）"
        );
        let scanned = crate::model_repair::scan_model_provider_tasks(&sessions, &info, None, false);
        let st = scanned.iter().find(|t| t.thread_id == tid).unwrap();
        assert_eq!(
            st.model_mismatch.as_deref(),
            Some(expected_model),
            "scan_model_provider_tasks 当前 model 不符（{case_label}）: {st:?}"
        );
        let unified = crate::unified_scan::scan_all_with_options(home, &sessions, &info, false);
        let ut = unified.iter().find(|t| t.thread_id == tid).unwrap();
        assert_eq!(
            ut.model_mismatch.as_deref(),
            Some(expected_model),
            "scan_all_with_options 当前 model 不符（{case_label}）"
        );
    };

    // 1) DB rollout_path 不命中 → 回退 (mtime, path)，list/detail/scan 均选更新的 new-m 而非字节大的 old-m。
    assert_all_interfaces("hcy-glm/new-m", "mtime 回退");

    // 2) DB rollout_path 明确指向 A → DB 路径优先，list/detail/scan 均选 A 的 old-m。
    let conn = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    conn.execute(
        "UPDATE threads SET rollout_path = ?1 WHERE id = ?2",
        rusqlite::params![
            format!("sessions/rollout-2026-01-01T00-00-00-{tid}.jsonl"),
            tid
        ],
    )
    .unwrap();
    drop(conn);
    assert_all_interfaces("hcy-kimi/old-m", "DB rollout_path 优先");

    // 3) A 的 `.jsonl` 被压缩为 `.jsonl.zst` 且另留陈旧 `.jsonl.zst` 竞争：DB 指 .jsonl 且磁盘同时有 .jsonl 时必须选精确 .jsonl。
    let zst_a = shard_a.with_file_name(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl.zst"));
    // 先写一个内容与 .jsonl 不同（stale-zst-m）的 zst 同名压缩文件，测试精确 .jsonl 优先于 .zst
    let raw_a = std::fs::read_to_string(&shard_a).unwrap();
    let raw_stale_zst = raw_a.replace("hcy-kimi/old-m", "hcy-kimi/stale-zst-m");
    std::fs::write(
        &zst_a,
        zstd::stream::encode_all(raw_stale_zst.as_bytes(), 3).unwrap(),
    )
    .unwrap();
    assert_all_interfaces(
        "hcy-kimi/old-m",
        "同时存在精确 .jsonl 与同名 .zst 时精确 .jsonl 优先",
    );

    // 移除精确 .jsonl（临时合成夹具自身文件），仅留 .jsonl.zst → .jsonl→.jsonl.zst 回退命中 A。
    std::fs::remove_file(&shard_a).unwrap();
    assert_all_interfaces("hcy-kimi/stale-zst-m", ".jsonl 缺失时回退 .jsonl.zst");
}

#[test]
fn shard_matches_zst_owner_isolation_and_schema_version_gate() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let sessions = crate::codex_paths::sessions_dir(home);
    std::fs::create_dir_all(&sessions).unwrap();

    let id_a = "019b0000-0000-7000-8000-000000000001";
    let id_b = "019b0000-0000-7000-8000-000000000002";

    // 1) `.jsonl` 索引路径回退匹配 `.jsonl.zst`
    let zst_a = sessions.join(format!("rollout-2026-01-01T00-00-00-{id_a}_c1.jsonl.zst"));
    let parent_a_text = format!(
        "{}\n",
        json!({"type": "session_meta", "payload": {"id": id_a}})
    );
    std::fs::write(
        &zst_a,
        zstd::stream::encode_all(parent_a_text.as_bytes(), 3).unwrap(),
    )
    .unwrap();
    let raw_index = format!("sessions/rollout-2026-01-01T00-00-00-{id_a}_c1.jsonl");
    assert_eq!(
        crate::model_repair::preferred_rollout_path(
            Some(std::path::Path::new(&raw_index)),
            &sessions
        )
        .as_deref(),
        Some(zst_a.as_path())
    );

    // 2) 不同线程使用相同后缀 `_c1` 时按 owner 隔离，互不碰撞；且 `.zst` 子分片不计可修复血缘断链
    let child_a = sessions.join(format!("rollout-2026-01-01T00-01-00-{id_a}_child.jsonl"));
    std::fs::write(
        &child_a,
        format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"id": id_a, "history_base": {"thread_id": "c1", "end_byte_offset": 99999, "end_ordinal_exclusive": 1}}})
        ),
    )
    .unwrap();
    let parent_b = sessions.join(format!("rollout-2026-01-01T00-00-00-{id_b}_c1.jsonl"));
    let big_line = format!(
        "{}\n",
        json!({"type": "session_meta", "payload": {"id": id_b, "pad": "x".repeat(2048)}})
    );
    std::fs::write(&parent_b, &big_line).unwrap();
    let child_b = sessions.join(format!(
        "rollout-2026-01-01T00-01-00-{id_b}_child.jsonl.zst"
    ));
    let child_b_text = format!(
        "{}\n",
        json!({"type": "session_meta", "payload": {"id": id_b, "history_base": {"thread_id": "c1", "end_byte_offset": 99999, "end_ordinal_exclusive": 1}}})
    );
    std::fs::write(
        &child_b,
        zstd::stream::encode_all(child_b_text.as_bytes(), 3).unwrap(),
    )
    .unwrap();

    // 3) state_6.sqlite 下 has_migration_schema 为 false，can_migrate 必须为 false
    let db = rusqlite::Connection::open(home.join("state_6.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, title TEXT, name TEXT, project_id TEXT, cwd TEXT,
            model_provider TEXT, model TEXT, reasoning_effort TEXT, thread_source TEXT,
            archived INTEGER, created_at INTEGER, updated_at INTEGER, rollout_path TEXT
        );",
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?1, 'A', 'A', NULL, NULL, 'custom', 'old', 'low', 'user', 0, 1, 2, ?2)",
        rusqlite::params![id_a, format!("sessions/rollout-2026-01-01T00-00-00-{id_a}_c1.jsonl")],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?1, 'B', 'B', NULL, NULL, 'custom', 'old', 'low', 'user', 0, 1, 2, ?2)",
        rusqlite::params![id_b, format!("sessions/rollout-2026-01-01T00-00-00-{id_b}_c1.jsonl")],
    )
    .unwrap();

    let info = ModelInfo {
        default_provider: "openai".to_string(),
        default_model: "gpt-5".to_string(),
        available_models: HashSet::from(["gpt-5".to_string()]),
    };
    let tasks = list_tasks(home, Some(&info), &TaskFilter::default());
    let ta = tasks.iter().find(|t| t.thread_id == id_a).unwrap();
    let tb = tasks.iter().find(|t| t.thread_id == id_b).unwrap();
    assert_eq!(ta.shard_format, ".jsonl.zst");
    assert_eq!(ta.lineage_breaks_count, 1);
    assert_eq!(tb.lineage_breaks_count, 0, "压缩子分片不计可修复血缘断链");
    assert!(
        !ta.can_migrate && !tb.can_migrate,
        "state_6.sqlite 必须禁止迁移"
    );
}

#[test]
fn project_source_and_parent_thread_inheritance_follow_real_assignments_only() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let sessions = home.join("sessions");
    fs::create_dir_all(&sessions).unwrap();

    let gs_conn = Connection::open(home.join(".codex-global-state.sqlite")).unwrap();
    gs_conn
        .execute_batch(
            "CREATE TABLE settings (scope TEXT, key TEXT, value TEXT, PRIMARY KEY(scope, key));",
        )
        .unwrap();
    gs_conn
        .execute(
            "INSERT INTO settings VALUES ('global', 'local-projects', ?1)",
            [serde_json::to_string(
                &json!([{"id": "pa", "name": "AssignedProj", "rootPaths": []}]),
            )
            .unwrap()],
        )
        .unwrap();
    gs_conn
        .execute(
            "INSERT INTO settings VALUES ('global', 'thread-project-assignments', ?1)",
            [serde_json::to_string(&json!({"t-assigned": {"projectId": "pa"}})).unwrap()],
        )
        .unwrap();
    drop(gs_conn);

    let cwd = tmp.path().join("cwd-folder-only-name");
    fs::create_dir_all(&cwd).unwrap();
    let make_rollout = |name: &str, id: &str, extra: Value| {
        let mut payload = json!({"id": id, "cwd": cwd.to_string_lossy()});
        for (k, v) in extra.as_object().unwrap() {
            payload[k] = v.clone();
        }
        let p = sessions.join(format!("rollout-2026-01-01T00-00-00-{name}.jsonl"));
        fs::write(
            &p,
            format!("{}\n", json!({"type":"session_meta","payload":payload})),
        )
        .unwrap();
        p
    };
    let p_a = make_rollout("a", "t-assigned", json!({}));
    let p_s = make_rollout("s", "t-state", json!({}));
    let p_c = make_rollout("c", "t-child", json!({"parent_thread_id": "t-assigned"}));
    let p_g = make_rollout(
        "g",
        "t-grand",
        json!({
            "source": {"subagent": {"thread_spawn": {"parent_thread_id": "t-child"}}}
        }),
    );
    let p_f = make_rollout("f", "t-fork", json!({"forked_from_id": "t-state"}));
    let p_u = make_rollout("u", "t-unassigned", json!({}));

    let conn = Connection::open(home.join("state_5.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT);
         INSERT INTO projects VALUES ('pdb', 'DbProj');
         CREATE TABLE threads (
            id TEXT PRIMARY KEY, name TEXT, project_id TEXT, cwd TEXT,
            model_provider TEXT, model TEXT, rollout_path TEXT, thread_source TEXT
         );",
    )
    .unwrap();
    let add_row = |tid: &str, pid: Option<&str>, src: Option<&str>, p: &std::path::Path| {
        conn.execute(
            "INSERT INTO threads VALUES (?1, ?1, ?2, ?3, 'openai', 'm', ?4, ?5)",
            rusqlite::params![tid, pid, cwd.to_string_lossy(), p.to_string_lossy(), src],
        )
        .unwrap();
    };
    add_row("t-assigned", Some("pdb"), None, &p_a);
    add_row("t-state", Some("pdb"), None, &p_s);
    add_row("t-child", None, Some("subagent"), &p_c);
    add_row("t-grand", None, Some("subagent"), &p_g);
    add_row("t-fork", None, None, &p_f);
    add_row("t-unassigned", None, None, &p_u);
    drop(conn);

    let tasks = list_tasks(
        home,
        None,
        &TaskFilter {
            include_guardian_review: true,
            ..Default::default()
        },
    );
    let find = |id: &str| tasks.iter().find(|t| t.thread_id == id).unwrap();

    // assignment 优先于 state_db project_id。
    assert_eq!(find("t-assigned").project.as_deref(), Some("AssignedProj"));
    assert_eq!(
        find("t-assigned").project_source.as_deref(),
        Some("assignment")
    );

    assert_eq!(find("t-state").project.as_deref(), Some("DbProj"));
    assert_eq!(find("t-state").project_source.as_deref(), Some("state_db"));

    assert_eq!(find("t-child").project_source.as_deref(), Some("parent"));
    assert_eq!(find("t-child").project.as_deref(), Some("AssignedProj"));
    assert_eq!(
        find("t-child").parent_thread_id.as_deref(),
        Some("t-assigned")
    );

    assert_eq!(find("t-grand").project_source.as_deref(), Some("parent"));
    assert_eq!(find("t-grand").project.as_deref(), Some("AssignedProj"));
    assert_eq!(find("t-grand").parent_thread_id.as_deref(), Some("t-child"));

    assert_eq!(find("t-fork").project.as_deref(), Some("DbProj"));
    assert_eq!(find("t-fork").project_source.as_deref(), Some("parent"));
    assert_eq!(find("t-fork").parent_thread_id.as_deref(), Some("t-state"));

    assert_eq!(find("t-unassigned").project, None);
    assert_eq!(find("t-unassigned").project_source, None);
    assert_eq!(find("t-unassigned").parent_thread_id, None);
}

fn s3_perf_fixture() -> (tempfile::TempDir, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "model_provider = \"openai\"\nmodel = \"gpt-5\"\n\n[model_providers.halcyon]\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
    )
    .unwrap();
    let conn = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT);
         INSERT INTO projects VALUES ('p1', 'ProjOne');
         CREATE TABLE threads (
            id TEXT PRIMARY KEY, title TEXT, name TEXT, project_id TEXT, cwd TEXT,
            model_provider TEXT, model TEXT, reasoning_effort TEXT, thread_source TEXT,
            archived INTEGER, created_at INTEGER, updated_at INTEGER, rollout_path TEXT,
            source TEXT, attached_thread_parent_id TEXT
         );",
    )
    .unwrap();
    let tids: Vec<String> = (0..4).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    let missing_cwd = home.join("definitely-missing-cwd");
    for (i, tid) in tids.iter().enumerate() {
        let cwd = if i == 2 {
            missing_cwd.clone()
        } else {
            home.to_path_buf()
        };
        let project_id = if i == 0 { Some("p1") } else { None };
        let parent = if i == 3 { Some(tids[0].as_str()) } else { None };
        let shard = home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        let mut lines = vec![serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z", "ordinal": 1, "type": "session_meta",
            "payload": {"id": tid, "session_id": tid, "model_provider": "halcyon", "cwd": cwd}
        })
        .to_string()];
        let img_count = match i {
            0 => 6,
            1 => 1,
            _ => 0,
        };
        for k in 0..img_count {
            let big = "A".repeat(70_000);
            lines.push(
                serde_json::json!({
                    "timestamp": "2026-01-01T00:00:01Z", "type": "response_item",
                    "payload": {"type": "function_call_output", "call_id": format!("c{k}"), "output": [{"type": "input_image", "image_url": format!("data:image/png;base64,{big}")}]}
                })
                .to_string(),
            );
        }
        if i == 1 {
            // 超 64KB 且含 input_image 字样但不是图片输出的行：不得误计。
            lines.push(
                serde_json::json!({
                    "type": "response_item",
                    "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": format!("input_image {}", "B".repeat(70_000))}]}
                })
                .to_string(),
            );
        }
        std::fs::write(&shard, lines.join("\n") + "\n").unwrap();
        conn.execute(
            "INSERT INTO threads (id, title, project_id, cwd, model_provider, model, reasoning_effort, thread_source, archived, created_at, updated_at, rollout_path, source, attached_thread_parent_id) VALUES (?1, 't', ?2, ?3, 'halcyon', 'hcy-kimi/k3.2-flash', 'low', 'user', 0, 1, 2, ?4, 'vscode', ?5)",
            rusqlite::params![
                tid,
                project_id,
                cwd.to_string_lossy(),
                format!("sessions/rollout-2026-01-01T00-00-00-{tid}.jsonl"),
                parent
            ],
        )
        .unwrap();
    }
    drop(conn);
    (dir, tids)
}

#[test]
fn s3_perf_list_and_unified_avoid_scan_file_with_identical_json() {
    let (dir, _) = s3_perf_fixture();
    let home = dir.path();
    let info = crate::rewrite::ModelInfo {
        default_provider: "openai".to_string(),
        default_model: "gpt-5".to_string(),
        available_models: ["gpt-5".to_string(), "hcy-kimi/k3.2-flash".to_string()]
            .into_iter()
            .collect(),
    };
    let filter = TaskFilter {
        include_archived: true,
        include_guardian_review: true,
        ..Default::default()
    };
    let golden_list = serde_json::to_value(list_tasks(home, Some(&info), &filter)).unwrap();
    let sessions = home.join("sessions");
    let golden_uni = serde_json::to_value(crate::unified_scan::scan_all_with_options(
        home, &sessions, &info, true,
    ))
    .unwrap();

    crate::repair::reset_test_io_counters();
    let after_list = serde_json::to_value(list_tasks(home, Some(&info), &filter)).unwrap();
    let after_uni = serde_json::to_value(crate::unified_scan::scan_all_with_options(
        home, &sessions, &info, true,
    ))
    .unwrap();
    assert_eq!(after_list, golden_list, "list_tasks 输出必须逐字不变");
    assert_eq!(after_uni, golden_uni, "unified_scan 输出必须逐字不变");
    let (scan_file_calls, _) = crate::repair::test_io_counters();
    assert_eq!(
        scan_file_calls, 0,
        "盘点与统一扫描不得再调用全内容 scan_file（实测调用 {scan_file_calls} 次）"
    );
}

#[test]
fn s3_perf_history_and_subset_enqueue_avoid_full_inventory_io() {
    use crate::auto_repair::{AutoRepair, RepairKinds, RepairRecord};
    let (dir, tids) = s3_perf_fixture();
    let home = dir.path();
    let rec = |tid: &str| RepairRecord {
        thread_id: tid.to_string(),
        title: Some("old".to_string()),
        project: Some("OldProj".to_string()),
        project_source: Some("assignment".to_string()),
        target_cwd: None,
        kinds: RepairKinds::model_only(),
        outcome: "done".to_string(),
        details: Vec::new(),
        executed_at: "2026-01-01 00:00:00".to_string(),
        elapsed_ms: None,
    };
    let records = vec![rec(&tids[0]), rec(&tids[3])];
    let golden_reproj =
        serde_json::to_value(AutoRepair::reproject_history(home, records.clone())).unwrap();
    crate::repair::reset_test_io_counters();
    let after_reproj = serde_json::to_value(AutoRepair::reproject_history(home, records)).unwrap();
    assert_eq!(after_reproj, golden_reproj, "reproject_history 输出不变");
    assert_eq!(
        crate::repair::test_io_counters(),
        (0, 0),
        "reproject_history 不应触发全内容 scan_file 或逐分片图片计数"
    );

    let data_dir = home.join("data");
    // 1) 显式提供商/模型变更只查选中项：报告一致且 scan_shard_metadata 调用少于全分片数。
    let mut ar = AutoRepair::load(&data_dir);
    let golden_p = serde_json::to_value(
        ar.enqueue_provider_change(home, &[tids[1].clone()], "halcyon", "hcy-kimi/new-model")
            .unwrap(),
    )
    .unwrap();
    ar.queue.items.clear();
    crate::repair::reset_test_io_counters();
    let after_p = serde_json::to_value(
        ar.enqueue_provider_change(home, &[tids[1].clone()], "halcyon", "hcy-kimi/new-model")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(after_p, golden_p);
    assert_eq!(crate::repair::test_io_counters(), (0, 0));

    // 2) CWD 子集入队。
    ar.queue.items.clear();
    let target_dir = home.to_string_lossy().to_string();
    let golden_cwd = serde_json::to_value(
        ar.enqueue_cwd_repair(home, &[tids[2].clone()], &target_dir)
            .unwrap(),
    )
    .unwrap();
    ar.queue.items.clear();
    crate::repair::reset_test_io_counters();
    let after_cwd = serde_json::to_value(
        ar.enqueue_cwd_repair(home, &[tids[2].clone()], &target_dir)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(after_cwd, golden_cwd);
    assert_eq!(crate::repair::test_io_counters(), (0, 0));

    // 3) 图片瘦身子集入队（读取 oversized_images）：数量结果一致且不跑 scan_file。
    ar.queue.items.clear();
    let sel_img = vec![tids[0].clone(), tids[1].clone()];
    let golden_img = serde_json::to_value(ar.enqueue_image_slim(home, &sel_img).unwrap()).unwrap();
    ar.queue.items.clear();
    reset_test_shard_meta_scans();
    crate::repair::reset_test_io_counters();
    let after_img = serde_json::to_value(ar.enqueue_image_slim(home, &sel_img).unwrap()).unwrap();
    assert_eq!(after_img, golden_img);
    assert_eq!(
        crate::repair::test_io_counters().0,
        0,
        "图片入队不应调用 scan_file"
    );
}

#[test]
fn s3_perf_collect_thread_shards_skips_heavy_shard_metadata() {
    let (dir, tids) = s3_perf_fixture();
    let index = index_shard_paths_by_owner(dir.path()).unwrap();
    for tid in &tids {
        assert_eq!(
            index.get(tid).cloned().unwrap_or_default(),
            collect_thread_shard_paths(dir.path(), tid).unwrap(),
            "owner 索引查表结果必须与逐任务 collect_thread_shard_paths 完全一致"
        );
        assert_eq!(index.get(tid).map(|v| v.len()), Some(1));
    }
    reset_test_shard_meta_scans();
    let paths = collect_thread_shard_paths(dir.path(), &tids[0]).unwrap();
    assert_eq!(paths.len(), 1);
    assert_eq!(
        test_shard_meta_scans(),
        0,
        "collect_thread_shard_paths 不得对每个分片跑 scan_shard_metadata（含 compacted/图片扫描）"
    );
}

#[test]
fn p1j_shard_line_markers_match_naive_windows_on_all_combinations() {
    let parts = [
        b"compacted".as_slice(),
        b"thread_settings_applied".as_slice(),
        b"turn_context".as_slice(),
        b"co",
        b"x",
        b"\xff\xfe",
        b"\"thread_settings_applied\"",
    ];
    fn naive(line: &[u8], needle: &[u8]) -> bool {
        line.windows(needle.len()).any(|w| w == needle)
    }
    fn check(corpus: &[Vec<u8>]) {
        for line in corpus {
            let expected = (
                naive(line, b"compacted"),
                naive(line, b"thread_settings_applied"),
                naive(line, b"turn_context"),
            );
            assert_eq!(
                shard_line_markers(line),
                expected,
                "标记判定必须与三次独立子串扫描完全一致"
            );
        }
    }
    let mut corpus: Vec<Vec<u8>> = vec![
        Vec::new(),
        vec![b'a'; 256 * 1024],
        [
            vec![b'x'; 128 * 1024],
            b"turn_context thread_settings_applied".to_vec(),
        ]
        .concat(),
    ];
    let mut stack = vec![(Vec::new(), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        corpus.push(cur.clone());
        if depth == 4 {
            continue;
        }
        for p in &parts {
            let mut next = cur.clone();
            next.extend_from_slice(p);
            stack.push((next, depth + 1));
        }
    }
    check(&corpus);
}

#[test]
fn p1j_scan_shard_metadata_preserves_settings_gate_and_record_type_checks() {
    let dir = TempWorkDir::new("p1j-meta");
    fs::create_dir_all(&*dir).unwrap();
    let tid = uuid::Uuid::new_v4().to_string();
    let shard = dir.join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
    let settings = json!({
        "model": "gpt-5.1", "model_provider_id": "openai", "cwd": dir.to_string_lossy(),
        "reasoning_effort": "low"
    });
    let lines = [
        json!({"type":"session_meta","ordinal":1,"timestamp":"2026-01-01T00:00:01Z","payload":{"id":tid,"model_provider":"openai","cwd":dir.to_string_lossy()}}),
        json!({"type":"compacted","ordinal":2,"timestamp":"2026-01-01T00:00:02Z","payload":{"replacement_history":[]}}),
        json!({"type":"turn_context","ordinal":3,"timestamp":"2026-01-01T00:00:03Z","payload":{"model":"gpt-5-tc"}}),
        // 非 settings 行正文提到 thread_settings_applied：不得当成权威设置更新模型。
        json!({"type":"response_item","ordinal":4,"timestamp":"2026-01-01T00:00:04Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"mention thread_settings_applied in prose"}]}}),
        json!({"type":"event_msg","ordinal":5,"timestamp":"2026-01-01T00:00:05Z","payload":{"type":"thread_settings_applied","thread_id":tid,"thread_settings":settings}}),
        // 非首行 session_meta 含 compacted 但不含 thread_settings_applied：observe 仍由 has_settings 门禁拦截。
        json!({"type":"session_meta","ordinal":6,"timestamp":"2026-01-01T00:00:06Z","payload":{"id":tid,"model_provider":"compact-meta-provider","note":"compacted"}}),
    ];
    let body: String = lines
        .iter()
        .map(|l| format!("{}\n", serde_json::to_string(l).unwrap()))
        .collect();
    fs::write(&shard, body).unwrap();

    let s = scan_shard_metadata(&shard, false).unwrap();
    assert_eq!(s.owner_id.as_deref(), Some(tid.as_str()));
    assert_eq!(s.authority_provider.as_deref(), Some("openai"));
    assert_eq!(s.authority_model.as_deref(), Some("gpt-5.1"));
    assert_eq!(s.turn_context_model.as_deref(), Some("gpt-5-tc"));
    assert!(s.latest_checkpoint_complex.is_some());
}
