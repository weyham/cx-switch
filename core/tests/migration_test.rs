use halcyon_core::{migration::preview, rewrite::ModelInfo};
use rusqlite::{params, Connection};
use serde_json::json;
use std::fs;
use std::path::PathBuf;

struct Fixture {
    dir: tempfile::TempDir,
    id: String,
    path: PathBuf,
    info: ModelInfo,
}

fn sample() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let root = dir.path().join("sessions");
    fs::create_dir(&root).unwrap();
    let path = root.join(format!("rollout-2025-01-01T00-00-00-{id}.jsonl"));
    let db = Connection::open(dir.path().join("state_5.sqlite")).unwrap();
    db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, model_provider TEXT, model TEXT, cwd TEXT, thread_source TEXT);").unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?1, ?2, 'custom', 'old', ?3, 'user')",
        params![id, path.to_str(), dir.path().join("missing").to_str()],
    )
    .unwrap();
    let mut lines = String::new();
    for (ordinal,(kind,payload)) in [
        ("session_meta",json!({"id":id,"model_provider":"custom"})),
        ("event_msg",json!({"type":"thread_settings_applied","thread_settings":{"model":"new","model_provider_id":"custom"}})),
        ("response_item",json!({"type":"message","role":"user","content":[{"type":"input_text","text":"sample-private-text"}]})),
        ("response_item",json!({"type":"reasoning","content":[{"type":"reasoning_text","text":"sample-private-text"}]})),
    ].into_iter().enumerate() {
        lines.push_str(&json!({"timestamp":"2025-01-01T00:00:00Z","type":kind,"ordinal":ordinal,"payload":payload}).to_string());
        lines.push('\n');
    }
    fs::write(&path, lines).unwrap();
    let info = ModelInfo {
        default_provider: "openai".into(),
        default_model: "new".into(),
        ..Default::default()
    };
    Fixture {
        dir,
        id,
        path,
        info,
    }
}

#[test]
fn preview_keeps_content_private_and_does_not_modify_storage() {
    let sample = sample();
    let home = sample.dir.path();
    let db = home.join("state_5.sqlite");
    let before = (fs::read(&db).unwrap(), fs::read(&sample.path).unwrap());
    let report = preview(
        home,
        &format!("codex://threads/{}", sample.id),
        &sample.info,
    )
    .unwrap();
    assert!(report.provider_conflict);
    assert_eq!(report.current_provider.as_deref(), Some("custom"));
    assert_eq!(report.current_model.as_deref(), Some("new"));
    assert_eq!(report.cwd_missing, Some(true));
    let value = serde_json::to_value(report).unwrap();
    assert_eq!(value["replay"]["messages"], 1, "{value}");
    assert_eq!(value["replay"]["reasoningContent"], 1);
    assert!(!value.to_string().contains("sample-private-text"));
    assert!(!value.to_string().contains(&sample.id));
    assert_eq!(
        before,
        (fs::read(&db).unwrap(), fs::read(&sample.path).unwrap())
    );
}

#[test]
fn preview_rejects_arbitrary_paths_stale_index_and_guardian() {
    let sample = sample();
    let home = sample.dir.path();
    let check = |input: &str| preview(home, input, &sample.info).is_err();
    assert!(check(sample.path.to_str().unwrap()));
    assert!(check(""));
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute("UPDATE threads SET thread_source='guardian_review'", [])
        .unwrap();
    assert!(check(&sample.id));
    db.execute(
        "UPDATE threads SET thread_source='user', rollout_path='missing.jsonl'",
        [],
    )
    .unwrap();
    assert!(check(&sample.id));
    let outside = home.join("rollout-outside.jsonl");
    fs::copy(&sample.path, &outside).unwrap();
    db.execute(
        "UPDATE threads SET rollout_path=?1",
        [outside.to_str().unwrap()],
    )
    .unwrap();
    assert!(check(&sample.id));
}

#[test]
fn preview_reports_incomplete_context_separately() {
    let sample = sample();
    let content = fs::read_to_string(&sample.path).unwrap();
    fs::write(&sample.path, content + "{broken\n").unwrap();
    let report = preview(sample.dir.path(), &sample.id, &sample.info).unwrap();
    assert!(report.provider_conflict);
    assert!(report.replay.is_none());
    assert!(report.replay_error.is_some());
}
