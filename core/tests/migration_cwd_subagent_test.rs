//! 跨提供商迁移、cwd 修复与子代理副本验收的集成回归测试。
//! 全部使用合成 UUID 与临时目录，不接触真实会话或生产数据。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use halcyon_core::auto_repair::{AutoRepair, ProviderChangeReport, RepairKinds, RepairRecord};
use halcyon_core::migration;
use halcyon_core::rewrite::ModelInfo;
use halcyon_core::task_center::{self, TaskFilter};
use serde_json::{json, Value};
use tempfile::TempDir;

static SERIAL: Mutex<()> = Mutex::new(());

fn lock_serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn assign_map(entries: Vec<(String, &str)>) -> Value {
    let mut map = serde_json::Map::new();
    for (tid, pid) in entries {
        map.insert(tid, json!({"projectId": pid}));
    }
    Value::Object(map)
}

struct Env {
    _tmp: TempDir,
    data_dir: PathBuf,
    home: PathBuf,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("app-data");
        let home = tmp.path().join("codex-home");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(home.join("archived_sessions")).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(
            home.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"new-model\"\n[model_providers.custom]\nname = \"custom\"\nbase_url = \"http://127.0.0.1:1/v1\"\n",
        )
        .unwrap();
        Self {
            _tmp: tmp,
            data_dir,
            home,
        }
    }

    fn global_state_sqlite(&self, assignments: &Value, projects: &Value) {
        let conn =
            rusqlite::Connection::open(self.home.join(".codex-global-state.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (scope TEXT, key TEXT, value TEXT, PRIMARY KEY(scope, key));",
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO settings VALUES ('global', 'local-projects', ?1)",
            [serde_json::to_string(projects).unwrap()],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO settings VALUES ('global', 'thread-project-assignments', ?1)",
            [serde_json::to_string(assignments).unwrap()],
        )
        .unwrap();
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.home.join("state_5.sqlite")).unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn add_task(
        &self,
        id: &str,
        provider: &str,
        model: &str,
        cwd: &Path,
        thread_source: Option<&str>,
        project_id: Option<&str>,
        extra_meta: Value,
        shard_name: Option<String>,
        extra_lines: &[Value],
    ) -> PathBuf {
        let file_name =
            shard_name.unwrap_or_else(|| format!("rollout-2026-01-01T00-00-00-{id}.jsonl"));
        let path = self.home.join("sessions").join(&file_name);
        let mut settings = json!({
            "model": model, "model_provider_id": provider, "cwd": cwd,
            "approval_policy": "never", "approvals_reviewer": "user",
            "permission_profile": {"type": "disabled"},
            "collaboration_mode": {"mode": "default", "settings": {"model": model}}
        });
        settings["reasoning_effort"] = json!("low");
        let mut records = vec![
            {
                let mut meta = json!({"id": id, "model_provider": provider, "cwd": cwd});
                for (k, v) in extra_meta.as_object().unwrap() {
                    meta[k] = v.clone();
                }
                json!({"timestamp":"2026-01-01T00:00:00Z","ordinal":1,"type":"session_meta","payload":meta})
            },
            json!({
                "timestamp": "2026-01-01T00:00:01Z", "ordinal": 2, "type": "event_msg",
                "payload": {"type": "thread_settings_applied", "thread_id": id, "thread_settings": settings}
            }),
        ];
        records.extend_from_slice(extra_lines);
        let mut content = String::new();
        for r in records {
            content.push_str(&serde_json::to_string(&r).unwrap());
            content.push('\n');
        }
        fs::write(&path, content).unwrap();

        let conn = self.db();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS threads (
                id TEXT PRIMARY KEY, name TEXT, title TEXT, project_id TEXT, cwd TEXT,
                model_provider TEXT, model TEXT, reasoning_effort TEXT, thread_source TEXT,
                archived INTEGER, created_at INTEGER, updated_at INTEGER, rollout_path TEXT,
                source TEXT
            );",
        )
        .unwrap();
        let src_json = match thread_source {
            Some("subagent") => Some(json!({"subagent":{"other":"spawn"}}).to_string()),
            _ => None,
        };
        conn.execute(
            "INSERT OR REPLACE INTO threads VALUES (?1, 'task', NULL, ?2, ?3, ?4, ?5, 'low', ?6, 0, 1, 2, ?7, ?8)",
            rusqlite::params![
                id,
                project_id,
                cwd.to_str(),
                provider,
                model,
                thread_source,
                path.to_str(),
                src_json,
            ],
        )
        .unwrap();
        path
    }

    fn summary(&self, tid: &str) -> halcyon_core::task_center::TaskSummary {
        task_center::list_tasks(
            &self.home,
            None,
            &TaskFilter {
                include_archived: true,
                include_guardian_review: true,
                ..Default::default()
            },
        )
        .into_iter()
        .find(|t| t.thread_id == tid)
        .unwrap()
    }
}

#[test]
fn subagent_requires_validation_holds_queue_until_approved() {
    let _g = lock_serial();
    let env = Env::new();
    let parent_dir = env.home.join("parent-cwd");
    fs::create_dir_all(&parent_dir).unwrap();
    let tid_sub = uuid::Uuid::new_v4().to_string();
    let tid_norm = uuid::Uuid::new_v4().to_string();
    env.add_task(
        &tid_sub,
        "openai",
        "old-model",
        &parent_dir,
        Some("subagent"),
        None,
        json!({}),
        None,
        &[],
    );
    env.add_task(
        &tid_norm,
        "openai",
        "old-model",
        &parent_dir,
        None,
        None,
        json!({}),
        None,
        &[],
    );

    let mut ar = AutoRepair::load(&env.data_dir);
    let report = ar
        .enqueue_provider_change(
            &env.home,
            std::slice::from_ref(&tid_sub),
            "openai",
            "new-model",
        )
        .unwrap();
    assert_eq!(
        report.enqueued, 1,
        "子代理同提供商切换模型应入队：{:?}",
        report.skipped
    );
    assert!(ar.queue.items[0].requires_validation);

    let report_norm = ar
        .enqueue_provider_change(
            &env.home,
            std::slice::from_ref(&tid_norm),
            "openai",
            "new-model",
        )
        .unwrap();
    assert_eq!(report_norm.enqueued, 1);
    assert!(
        !ar.queue
            .items
            .iter()
            .find(|i| i.thread_id == tid_norm)
            .unwrap()
            .requires_validation
    );

    // 持久化旧字段缺失时默认 false。
    let mut raw_queue: Value = serde_json::to_value(&ar.queue).unwrap();
    for item in raw_queue["items"].as_array_mut().unwrap() {
        item.as_object_mut().unwrap().remove("requiresValidation");
    }
    fs::write(
        env.data_dir.join("auto-repair-queue.json"),
        serde_json::to_string(&raw_queue).unwrap(),
    )
    .unwrap();
    let mut ar = AutoRepair::load(&env.data_dir);
    assert!(ar.queue.items.iter().all(|i| !i.requires_validation));

    // 重新设置子代理项为待验收，其余正常项放行。
    ar.queue.items[0].requires_validation = true;
    ar.save();
    let mut ar = AutoRepair::load(&env.data_dir);
    assert!(ar.queue.items.iter().any(|i| i.requires_validation));
    assert_eq!(
        ar.queue.ready_count(10_000),
        1,
        "待验收项不得计入 ready_count"
    );

    assert!(ar.approve_subagent_migration(std::slice::from_ref(&tid_sub)) == 1);
    assert!(
        ar.approve_subagent_migration(std::slice::from_ref(&tid_sub)) == 0,
        "重复放行幂等"
    );

    // 持久化重载后指定项 requires_validation 已清除。
    let reloaded = AutoRepair::load(&env.data_dir);
    assert!(
        !reloaded
            .queue
            .items
            .iter()
            .find(|i| i.thread_id == tid_sub)
            .unwrap()
            .requires_validation
    );
}

#[test]
fn cwd_enqueue_gate_only_missing_cwd_and_history_reprojection_does_not_write_file() {
    let env = Env::new();
    let valid_dir = env.home.join("existing-cwd");
    fs::create_dir_all(&valid_dir).unwrap();
    let new_dir = env.home.join("replacement-cwd");
    fs::create_dir_all(&new_dir).unwrap();
    let parent_id = uuid::Uuid::new_v4().to_string();
    let missing_tid = uuid::Uuid::new_v4().to_string();
    let valid_tid = uuid::Uuid::new_v4().to_string();

    let missing_cwd = env.home.join("gone-dir");
    env.add_task(
        &missing_tid,
        "openai",
        "m1",
        &missing_cwd,
        Some("subagent"),
        None,
        json!({
            "parent_thread_id": parent_id
        }),
        None,
        &[],
    );
    env.add_task(
        &valid_tid,
        "openai",
        "m1",
        &valid_dir,
        None,
        None,
        json!({}),
        None,
        &[],
    );
    // 父任务在另一条目录下且拥有 assignment 项目归属。
    let parent_cwd = env.home.join("parent-real-cwd");
    fs::create_dir_all(&parent_cwd).unwrap();
    env.add_task(
        &parent_id,
        "openai",
        "m1",
        &parent_cwd,
        None,
        None,
        json!({}),
        None,
        &[],
    );
    let proj_root = env.home.join("project-root");
    fs::create_dir_all(&proj_root).unwrap();
    env.global_state_sqlite(
        &assign_map(vec![(parent_id.clone(), "proj-1")]),
        &json!([{"id": "proj-1", "name": "RealProject", "rootPaths": [proj_root]}]),
    );

    assert_eq!(env.summary(&missing_tid).cwd_exists, Some(false));
    assert_eq!(
        env.summary(&missing_tid).project_source.as_deref(),
        Some("parent")
    );
    assert_eq!(env.summary(&valid_tid).cwd_exists, Some(true));
    assert_eq!(
        env.summary(&valid_tid).project,
        None,
        "无归属任务不得用 cwd 目录名当项目"
    );

    let mut ar = AutoRepair::load(&env.data_dir);
    // 非法目标目录拒绝。
    assert!(ar
        .enqueue_cwd_repair(
            &env.home,
            std::slice::from_ref(&missing_tid),
            "relative/path",
        )
        .is_err());
    assert!(ar
        .enqueue_cwd_repair(
            &env.home,
            std::slice::from_ref(&missing_tid),
            env.home.join("no-such-dir").to_str().unwrap()
        )
        .is_err());

    let report: ProviderChangeReport = ar
        .enqueue_cwd_repair(
            &env.home,
            &[missing_tid.clone(), valid_tid.clone()],
            new_dir.to_str().unwrap(),
        )
        .unwrap();
    assert_eq!(report.enqueued, 1);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].thread_id, valid_tid);
    let item = &ar.queue.items[0];
    assert_eq!(item.thread_id, missing_tid);
    assert!(item.kinds.cwd && !item.kinds.model && !item.kinds.migration);
    let stored_target = std::path::PathBuf::from(
        item.target_cwd
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .expect("入队后必须记录非空目标 cwd"),
    );
    assert!(
        stored_target.is_absolute() && stored_target.is_dir(),
        "存储的目标 cwd 必须是存在的本机绝对目录"
    );
    assert_eq!(
        stored_target
            .canonicalize()
            .expect("存储的目标 cwd 必须可规范化"),
        new_dir.canonicalize().expect("new_dir 必须可规范化"),
        "长路径与 8.3 短路径应解析为同一目标目录"
    );
    assert!(!item.requires_validation);
    assert_eq!(
        item.project.as_deref(),
        Some("RealProject"),
        "子任务项目名来自父项目继承"
    );

    // 入队不得写入项目归属 assignment。
    let gs = rusqlite::Connection::open(env.home.join(".codex-global-state.sqlite")).unwrap();
    let assign_raw: String = gs
        .query_row(
            "SELECT value FROM settings WHERE scope='global' AND key='thread-project-assignments'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        !assign_raw.contains(&missing_tid),
        "cwd 修复不得写入子任务 assignment"
    );

    // 历史重投影：子任务后来获得明确 assignment 后，读取历史按新归属显示，文件字节不变。
    let hist_file = env.data_dir.join("repair-history.jsonl");
    let rec = RepairRecord {
        thread_id: missing_tid.clone(),
        title: None,
        project: Some("StaleProj".into()),
        project_source: None,
        target_cwd: None,
        kinds: RepairKinds {
            model: false,
            migration: false,
            cwd: true,
            roots: false,
            lineage: false,
            images: false,
        },
        outcome: "done".into(),
        details: vec![],
        executed_at: "2026-01-01 00:00:00".into(),
        elapsed_ms: None,
    };
    ar.append_history(&rec);
    let before_file = fs::read(&hist_file).unwrap();
    let proj2 = env.home.join("project2");
    fs::create_dir_all(&proj2).unwrap();
    env.global_state_sqlite(
        &assign_map(vec![
            (parent_id.clone(), "proj-1"),
            (missing_tid.clone(), "proj-2"),
        ]),
        &json!([
            {"id": "proj-1", "name": "RealProject", "rootPaths": [proj_root]},
            {"id": "proj-2", "name": "NewOwnProj", "rootPaths": [proj2]}
        ]),
    );
    let loaded = AutoRepair::load_history(&env.data_dir);
    let projected = AutoRepair::reproject_history(&env.home, loaded);
    assert_eq!(projected[0].project.as_deref(), Some("NewOwnProj"));
    assert_eq!(projected[0].project_source.as_deref(), Some("assignment"));
    assert_eq!(
        fs::read(&hist_file).unwrap(),
        before_file,
        "重投影不得改写历史文件"
    );
}

#[test]
fn lineage_archived_parent_read_only_duplicate_refs_and_non_monotonic_ordinals() {
    let env = Env::new();
    let cwd = env.home.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let root_tid = uuid::Uuid::new_v4().to_string();
    let suffix_ref = uuid::Uuid::new_v4().to_string();

    // 根分片放在 archived_sessions（父分片归档只读），子分片在 sessions。
    let root_session_id = uuid::Uuid::new_v4().to_string();
    let parent_content = format!(
        "{}\n{}\n",
        serde_json::to_string(&json!({"type":"session_meta","ordinal":1,"timestamp":"2026-01-01T00:00:00Z","payload":{"id":root_tid,"session_id":root_session_id,"model_provider":"openai","cwd":cwd}})).unwrap(),
        serde_json::to_string(&json!({"type":"response_item","ordinal":2,"timestamp":"2026-01-01T00:00:01Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"synthetic"}]}})).unwrap()
    );
    let parent_path = env
        .home
        .join("archived_sessions")
        .join(format!("rollout-2026-01-01T00-00-00-{root_tid}.jsonl"));
    fs::write(&parent_path, &parent_content).unwrap();
    let parent_bytes = fs::read(&parent_path).unwrap();
    let parent_len = parent_bytes.len() as u64;

    // 子分片：非单调 ordinal（5 后 4 再 6），session_id 指向别的根会话不应导致失败（首行 id 仍是分片 owner）。
    // history_base 指父分片 ref（根分片 ref = root_tid）。
    let child_name = format!("rollout-2026-01-02T00-00-00-{root_tid}_{suffix_ref}.jsonl");
    let child_path = env.home.join("sessions").join(&child_name);
    let settings = json!({
        "model":"old-model", "model_provider_id":"custom", "cwd": cwd,
        "approval_policy":"never", "approvals_reviewer":"user", "permission_profile":{"type":"disabled"},
        "collaboration_mode":{"mode":"default","settings":{"model":"old-model"}}
    });
    let child_records = [
        json!({"type":"session_meta","ordinal":5,"timestamp":"2026-01-02T00:00:00Z","payload":{
            "id": root_tid, "session_id": uuid::Uuid::new_v4().to_string(), "model_provider":"custom", "cwd":cwd,
            "history_base": {"thread_id": root_tid, "end_ordinal_exclusive": 3, "end_byte_offset": parent_len}
        }}),
        json!({"type":"event_msg","ordinal":4,"timestamp":"2026-01-02T00:00:01Z","payload":{"type":"thread_settings_applied","thread_id":root_tid,"thread_settings":settings}}),
        json!({"type":"response_item","ordinal":6,"timestamp":"2026-01-02T00:00:02Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}}),
    ];
    let mut child_text = String::new();
    for r in child_records {
        child_text.push_str(&format!("{r}\n"));
    }
    // 先建 DB 行（直接指向子分片，不额外生成同名根分片文件），再写入自定义子分片内容。
    env.add_task(
        &root_tid,
        "custom",
        "old-model",
        &cwd,
        None,
        None,
        json!({}),
        Some(child_name.clone()),
        &[],
    );
    fs::write(&child_path, &child_text).unwrap();

    let info = ModelInfo {
        default_provider: "openai".into(),
        default_model: "new-model".into(),
        available_models: ["new-model".into()].into_iter().collect(),
    };
    let preview = migration::preview(&env.home, &root_tid, &info).unwrap();
    assert!(
        preview.replay_error.is_none(),
        "非单调 ordinal / 归档父分片 / 根 session_id 不同都应通过预检：{:?}",
        preview.replay_error
    );
    assert_eq!(preview.replay.as_ref().unwrap().messages, 2);

    // 跨目录重复 ref：archived_sessions 与 sessions 存在同名同 ref 文件 -> fail closed。
    let dup_in_sessions = env
        .home
        .join("sessions")
        .join(format!("rollout-2026-01-01T00-00-00-{root_tid}.jsonl"));
    fs::write(&dup_in_sessions, &parent_bytes).unwrap();
    let preview_dup = migration::preview(&env.home, &root_tid, &info).unwrap();
    assert!(
        preview_dup.replay.is_none(),
        "跨目录重复 ref 必须 fail closed"
    );
    assert!(preview_dup.replay_error.is_some());

    assert_eq!(
        fs::read(&parent_path).unwrap(),
        parent_bytes,
        "归档父分片只读不得修改"
    );
    let _ = child_path;
}

#[test]
fn provider_change_rejects_mixed_batch_but_allows_pure_subagent_batch() {
    let _g = lock_serial();
    let env = Env::new();
    let cwd = env.home.join("batch-cwd");
    fs::create_dir_all(&cwd).unwrap();
    let sub1 = uuid::Uuid::new_v4().to_string();
    let sub2 = uuid::Uuid::new_v4().to_string();
    let normal = uuid::Uuid::new_v4().to_string();
    for (tid, src) in [
        (&sub1, Some("subagent")),
        (&sub2, Some("subagent")),
        (&normal, None),
    ] {
        env.add_task(
            tid,
            "openai",
            "old-model",
            &cwd,
            src,
            None,
            json!({}),
            None,
            &[],
        );
    }

    let mut ar = AutoRepair::load(&env.data_dir);
    // 先放一个普通待执行项，验证混批拒绝完全不改变现有队列。
    let pre = ar
        .enqueue_provider_change(
            &env.home,
            std::slice::from_ref(&normal),
            "openai",
            "new-model",
        )
        .unwrap();
    assert_eq!(pre.enqueued, 1);
    ar.save();
    let queue_file_before = fs::read(env.data_dir.join("auto-repair-queue.json")).unwrap();
    let items_before = ar.queue.items.len();

    for batch in [
        vec![sub1.clone(), normal.clone()],
        vec![normal.clone(), sub2.clone()],
    ] {
        let err = ar
            .enqueue_provider_change(&env.home, &batch, "openai", "new-model")
            .unwrap_err();
        assert!(err.contains("不能混入同一批"), "{err}");
        assert_eq!(ar.queue.items.len(), items_before);
        assert_eq!(
            fs::read(env.data_dir.join("auto-repair-queue.json")).unwrap(),
            queue_file_before,
            "混批拒绝后磁盘队列文件也不得改变"
        );
    }

    // 纯子代理批次可入队，且每条 requires_validation = true。
    let sub_report = ar
        .enqueue_provider_change(
            &env.home,
            &[sub1.clone(), sub2.clone()],
            "openai",
            "new-model",
        )
        .unwrap();
    assert_eq!(sub_report.enqueued, 2);
    for item in ar.queue.items.iter().filter(|i| i.thread_id != normal) {
        assert!(item.requires_validation);
    }
    let normal_item = ar
        .queue
        .items
        .iter()
        .find(|i| i.thread_id == normal)
        .unwrap();
    assert!(!normal_item.requires_validation);
}

#[test]
fn classify_source_uses_real_parent_identity_not_lineage_base() {
    let env = Env::new();
    let cwd = env.home.join("src-cwd");
    fs::create_dir_all(&cwd).unwrap();
    let tid_norm = uuid::Uuid::new_v4().to_string();
    let root_name = format!("rollout-2026-01-01T00-00-00-{tid_norm}.jsonl");
    env.add_task(
        &tid_norm,
        "openai",
        "m1",
        &cwd,
        None,
        None,
        json!({}),
        Some(root_name.clone()),
        &[],
    );
    let root_len = fs::metadata(env.home.join("sessions").join(&root_name))
        .unwrap()
        .len();
    // 同一普通任务的续写分片：只有 history_base（同 owner 续写），无 parent_thread_id / forked_from_id / subagent。
    let child_suffix = uuid::Uuid::new_v4().to_string();
    let cont_name = format!("rollout-2026-01-01T01-00-00-{tid_norm}_{child_suffix}.jsonl");
    env.add_task(&tid_norm, "openai", "m1", &cwd, None, None, json!({
        "history_base": {"thread_id": tid_norm, "end_byte_offset": root_len, "end_ordinal_exclusive": 3}
    }), Some(cont_name), &[]);
    assert_eq!(
        env.summary(&tid_norm).source,
        "normal",
        "仅含 history_base 的普通续写线程必须是 normal"
    );

    let tid_sub = uuid::Uuid::new_v4().to_string();
    env.add_task(
        &tid_sub,
        "openai",
        "m1",
        &cwd,
        Some("subagent"),
        None,
        json!({}),
        None,
        &[],
    );
    assert_eq!(env.summary(&tid_sub).source, "subagent");

    let tid_fork = uuid::Uuid::new_v4().to_string();
    env.add_task(
        &tid_fork,
        "openai",
        "m1",
        &cwd,
        None,
        None,
        json!({"forked_from_id": tid_norm}),
        None,
        &[],
    );
    assert_eq!(
        env.summary(&tid_fork).source,
        "subagent",
        "真实 fork（forked_from_id）归为 subagent"
    );
}
