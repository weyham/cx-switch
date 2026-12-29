//! P1-F 分片索引完整性与删前备份阻断测试：超大首行分片不得静默漏索引并放行删除。

use std::cell::Cell;
use std::path::Path;

use halcyon_core::appserver::{run_batch_with_probe, BatchItemStatus};
use halcyon_core::task_center::{
    backup_thread_shards, collect_thread_shard_paths, index_shard_paths_by_owner,
};
use serde_json::json;

const TID: &str = "12345678-1234-4234-8234-123456789abc";

fn write_rollout_with_first_line(path: &Path, tid: &str, pad_bytes: usize) {
    let meta = json!({
        "type": "session_meta",
        "payload": {
            "id": tid,
            "model_provider": "openai",
            "cwd": "C:\\work",
            "extra_pad": "x".repeat(pad_bytes),
        }
    })
    .to_string();
    let second = json!({
        "type": "event_msg",
        "payload": { "type": "noop" }
    })
    .to_string();
    std::fs::write(path, format!("{meta}\n{second}\n")).unwrap();
}

#[test]
fn two_valid_shards_both_indexed_and_backed_up() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let a = sessions.join(format!("rollout-a-{TID}.jsonl"));
    let b = sessions.join(format!("rollout-b-{TID}.jsonl"));
    write_rollout_with_first_line(&a, TID, 32);
    write_rollout_with_first_line(&b, TID, 64);

    let index = index_shard_paths_by_owner(home).unwrap();
    let owned = index.get(TID).expect("两个合法分片都应进入 owner 索引");
    assert_eq!(owned.len(), 2, "普通合法分片索引行为与基线一致: {owned:?}");

    let data_dir = home.join("data");
    let backup_dir = backup_thread_shards(&data_dir, home, TID, owned).unwrap();
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(backup_dir.join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["files"].as_array().unwrap().len(), 2);
}

#[test]
fn oversized_64mib_first_line_must_not_silently_skip_and_allow_delete() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let a = sessions.join(format!("rollout-small-{TID}.jsonl"));
    let b = sessions.join(format!("rollout-huge-{TID}.jsonl"));
    write_rollout_with_first_line(&a, TID, 32);
    // 构造合法 JSON 单条 session_meta 首行超过 64 MiB。
    let over_64mib = (64 * 1024 * 1024) + 4096;
    write_rollout_with_first_line(&b, TID, over_64mib);
    assert!(
        std::fs::metadata(&b).unwrap().len() > (64 * 1024 * 1024) + 1024,
        "测试夹具首行必须真实超过 64 MiB"
    );

    let err =
        index_shard_paths_by_owner(home).expect_err("超大首行分片不得静默漏索引，必须显式报错");
    assert!(err.contains("首行"), "错误应明确指出首行超限: {err}");
    assert!(!err.contains("xxxx"), "错误信息不得携带首行填充内容");
    assert!(collect_thread_shard_paths(home, TID).is_err());

    let delete_calls = Cell::new(0);
    let data_dir = home.join("data");
    let outcomes = run_batch_with_probe(
        &[TID.to_string()],
        || false,
        |id| {
            let index = index_shard_paths_by_owner(home)?;
            let shards = index.get(id).cloned().unwrap_or_default();
            let _backup = backup_thread_shards(&data_dir, home, id, &shards)?;
            delete_calls.set(delete_calls.get() + 1);
            Ok(None)
        },
    );
    assert_eq!(
        delete_calls.get(),
        0,
        "分片备份索引不完整时绝不能放行官方删除"
    );
    assert_eq!(outcomes[0].status, BatchItemStatus::Failed);
    assert!(outcomes[0]
        .error
        .as_deref()
        .is_some_and(|e| e.contains("首行")));
}
#[test]
fn p1f_invalid_json_missing_owner_and_non_dir_root_fail_closed_preserving_unrelated() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let a = sessions.join(format!("rollout-a-{TID}.jsonl"));
    let b = sessions.join(format!("rollout-b-{TID}.jsonl"));
    write_rollout_with_first_line(&a, TID, 16);
    // 明确无关节点：备份文件、非 jsonl 文件、空子目录均不得导致误报错，也不得混入索引。
    std::fs::write(sessions.join("rollout-old.jsonl.bak-slim"), b"not json\n").unwrap();
    std::fs::write(sessions.join("notes.txt"), b"hello\n").unwrap();
    std::fs::create_dir_all(sessions.join("2026").join("01").join("02")).unwrap();

    assert_eq!(
        index_shard_paths_by_owner(home)
            .unwrap()
            .get(TID)
            .map(|v| v.len()),
        Some(1)
    );

    // 1) 首行 JSON 非法：不得静默跳过。
    std::fs::write(&b, b"{not-valid-json\n").unwrap();
    assert!(index_shard_paths_by_owner(home).is_err());
    assert!(collect_thread_shard_paths(home, TID).is_err());

    // 2) JSON 合法但缺少可归属 owner：不得静默跳过。
    std::fs::write(
        &b,
        format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"cwd": "C:/work"}})
        ),
    )
    .unwrap();
    assert!(index_shard_paths_by_owner(home).is_err());
    std::fs::write(
        &b,
        format!(
            "{}\n",
            json!({"type": "session_meta", "payload": {"id": "   "}})
        ),
    )
    .unwrap();
    assert!(index_shard_paths_by_owner(home).is_err());

    // 3) 恢复正常分片后：嵌套目录里的合法分片同样完整索引。
    write_rollout_with_first_line(&b, TID, 16);
    let other_tid = "22345678-1234-4234-8234-123456789abc";
    let nested = sessions
        .join("2026")
        .join("01")
        .join("02")
        .join(format!("rollout-c-{other_tid}.jsonl"));
    write_rollout_with_first_line(&nested, other_tid, 8);
    let index = index_shard_paths_by_owner(home).unwrap();
    assert_eq!(index.get(TID).map(|v| v.len()), Some(2));
    assert_eq!(index.get(other_tid).map(|v| v.len()), Some(1));

    // 4) sessions 路径存在但不是目录：I/O 拓扑异常显式 Err，不当空目录放行。
    let dir2 = tempfile::tempdir().unwrap();
    std::fs::write(dir2.path().join("sessions"), b"not a directory").unwrap();
    assert!(index_shard_paths_by_owner(dir2.path()).is_err());
}

#[cfg(windows)]
#[test]
fn p1f_locked_shard_share_mode_zero_fails_index_and_zero_delete() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let a = sessions.join(format!("rollout-a-{TID}.jsonl"));
    let b = sessions.join(format!("rollout-b-{TID}.jsonl"));
    write_rollout_with_first_line(&a, TID, 32);
    write_rollout_with_first_line(&b, TID, 64);

    assert_eq!(
        index_shard_paths_by_owner(home)
            .unwrap()
            .get(TID)
            .map(|v| v.len()),
        Some(2),
        "锁定前两份分片均能索引"
    );

    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&b)
        .expect("以 share_mode(0) 独占锁定第二份分片");

    let err = index_shard_paths_by_owner(home)
        .expect_err("被独占锁定的分片不可读时必须整体 Err，不得返回残缺 indexed=1");
    assert!(
        err.contains("不可读") || err.contains("索引"),
        "错误信息说明不可读分片: {err}"
    );
    assert!(collect_thread_shard_paths(home, TID).is_err());

    let delete_calls = Cell::new(0);
    let data_dir = home.join("data");
    let outcomes = run_batch_with_probe(
        &[TID.to_string()],
        || false,
        |id| {
            let index = index_shard_paths_by_owner(home)?;
            let shards = index.get(id).cloned().unwrap_or_default();
            let _backup = backup_thread_shards(&data_dir, home, id, &shards)?;
            delete_calls.set(delete_calls.get() + 1);
            Ok(None)
        },
    );
    assert_eq!(delete_calls.get(), 0, "分片被锁不可读时删除闭包必须零调用");
    assert_eq!(outcomes[0].status, BatchItemStatus::Failed);
    let backups_root = data_dir.join("deleted-backups");
    assert!(
        !backups_root.exists()
            || std::fs::read_dir(&backups_root)
                .map(|mut i| i.next().is_none())
                .unwrap_or(true),
        "索引失败时不得产生任何删前备份目录"
    );

    drop(lock);
    assert_eq!(
        index_shard_paths_by_owner(home)
            .unwrap()
            .get(TID)
            .map(|v| v.len()),
        Some(2),
        "解除锁定后索引恢复正常"
    );
}
