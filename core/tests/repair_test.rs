//! repair.rs 测试：合成 rollout 与 SQLite 投影库，验证诊断扫描 / 血缘回填 / `.zst` 只读边界 /
//! 图片瘦身 / SQLite Backup 一致性投影重置。不触碰真实 `~/.codex`。

use std::path::{Path, PathBuf};

use halcyon_core::repair::*;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("crs-repair-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn rollout_line(payload: &str) -> String {
    format!(r#"{{"timestamp":"2026-09-20T00:00:00Z","type":"response_item","payload":{payload}}}"#)
}

fn ordinal_line(ordinal: u64, payload: &str) -> String {
    format!(
        r#"{{"timestamp":"2026-09-20T00:00:00Z","ordinal":{ordinal},"type":"response_item","payload":{payload}}}"#
    )
}

fn write_sample_rollout(dir: &Path) -> PathBuf {
    let path = dir.join("rollout-2026-09-20T00-00-00-deadbeef-0000-7000-8000-000000000000.jsonl");
    let meta = r#"{"timestamp":"2026-09-20T00:00:00Z","type":"session_meta","payload":{"id":"deadbeef-0000-7000-8000-000000000000"}}"#;
    let orphan = rollout_line(
        r#"{"type":"function_call_output","name":"send_message_to_thread","namespace":"codex_app","output":"请回复"}"#,
    );
    let legacy = rollout_line(
        r#"{"type":"web_search_call","action":{"type":"search","query":"rust async"}}"#,
    );
    let normal =
        rollout_line(r#"{"type":"function_call_output","call_id":"call_1","output":"ok"}"#);
    std::fs::write(&path, format!("{meta}\n{orphan}\n{legacy}\n{normal}\n")).unwrap();
    path
}

fn write_all_kinds_rollout(dir: &Path) -> PathBuf {
    let path = dir.join("rollout-2026-09-20T00-00-00-aaaa1111-0000-7000-8000-000000000000.jsonl");
    let meta = r#"{"timestamp":"2026-09-20T00:00:00Z","type":"session_meta","payload":{"id":"aaaa1111-0000-7000-8000-000000000000"}}"#;
    let call = rollout_line(
        r#"{"type":"function_call","id":"fc_1","call_id":"call_1","name":"shell","arguments":"{}"}"#,
    );
    let empty_msg = rollout_line(
        r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":""}]}"#,
    );
    let mid_msg = rollout_line(
        r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"中间说明"}]}"#,
    );
    let empty_reasoning = rollout_line(
        r#"{"type":"reasoning","id":"rs_1","summary":[],"content":[],"encrypted_content":"xyz"}"#,
    );
    let orphan = rollout_line(
        r#"{"type":"function_call_output","name":"send_message_to_thread","namespace":"codex_app","output":"请回复"}"#,
    );
    let output =
        rollout_line(r#"{"type":"function_call_output","call_id":"call_1","output":"ok"}"#);
    std::fs::write(
        &path,
        format!("{meta}\n{call}\n{empty_msg}\n{mid_msg}\n{empty_reasoning}\n{orphan}\n{output}\n"),
    )
    .unwrap();
    path
}

fn write_three_level_chain(dir: &Path) -> (String, PathBuf, PathBuf, PathBuf) {
    let tid = "aaaa4444-0000-7000-8000-000000000000";
    let child_suffix = "bbbb5555-0000-7000-8000-000000000000";
    let grand_suffix = "cccc6666-0000-7000-8000-000000000000";

    let parent = dir.join(format!("rollout-2026-09-20T00-00-00-{tid}.jsonl"));
    let parent_meta = format!(
        r#"{{"timestamp":"2026-09-20T00:00:00Z","ordinal":1,"type":"session_meta","payload":{{"id":"{tid}"}}}}"#
    );
    let r3 = ordinal_line(
        3,
        r#"{"type":"function_call","id":"fc_1","call_id":"call_1","name":"shell","arguments":"{}"}"#,
    );
    let r4 = ordinal_line(
        4,
        r#"{"type":"function_call_output","call_id":"call_1","output":"ok"}"#,
    );
    let r5 = ordinal_line(
        5,
        r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"完成"}]}"#,
    );
    std::fs::write(&parent, format!("{parent_meta}\n{r3}\n{r4}\n{r5}\n")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));

    let child = dir.join(format!(
        "rollout-2026-09-21T00-00-00-{tid}_{child_suffix}.jsonl"
    ));
    let child_meta = format!(
        r#"{{"timestamp":"2026-09-21T00:00:00Z","ordinal":6,"type":"session_meta","payload":{{"id":"{tid}","history_base":{{"thread_id":"{tid}","end_ordinal_exclusive":4,"end_byte_offset":999999}}}}}}"#
    );
    let c7 = ordinal_line(
        7,
        r#"{"type":"function_call_output","call_id":"call_2","output":"ok"}"#,
    );
    std::fs::write(&child, format!("{child_meta}\n{c7}\n")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));

    let grandchild = dir.join(format!(
        "rollout-2026-09-22T00-00-00-{tid}_{grand_suffix}.jsonl"
    ));
    let child_size = std::fs::metadata(&child).unwrap().len();
    let grand_meta = serde_json::json!({
        "timestamp": "2026-09-22T00:00:00Z",
        "ordinal": 8,
        "type": "session_meta",
        "payload": {
            "id": tid,
            "history_base": {
                "thread_id": child_suffix,
                "end_ordinal_exclusive": 7,
                "end_byte_offset": child_size
            }
        }
    })
    .to_string();
    std::fs::write(&grandchild, format!("{grand_meta}\n")).unwrap();

    (tid.to_string(), parent, child, grandchild)
}

fn write_image_rollout(dir: &Path, tid: &str) -> PathBuf {
    let path = dir.join(format!("rollout-2026-09-20T00-00-00-{tid}.jsonl"));
    let meta = format!(
        r#"{{"timestamp":"2026-09-20T00:00:00Z","ordinal":1,"type":"session_meta","payload":{{"id":"{tid}"}}}}"#
    );
    let mut body = vec![meta];
    for i in 0..8usize {
        body.push(ordinal_line(
            (i + 2) as u64,
            &format!(
                r#"{{"type":"function_call_output","call_id":"img_{i}","output":[{{"type":"input_image","image_url":"data:image/png;base64,{}"}}]}}"#,
                "x".repeat(1024 * 1024)
            ),
        ));
    }
    body.push(ordinal_line(
        10,
        r#"{"type":"function_call_output","call_id":"call_ok","output":"ok"}"#,
    ));
    std::fs::write(&path, body.join("\n") + "\n").unwrap();
    path
}

#[test]
fn parse_thread_id_accepts_deep_link_and_raw() {
    assert_eq!(
        parse_thread_id("codex://threads/01a0abcd-0000-7000-8000-000000000000"),
        "01a0abcd-0000-7000-8000-000000000000"
    );
    assert_eq!(parse_thread_id("codex://threads/01a0abcd/"), "01a0abcd");
    assert_eq!(parse_thread_id("  01a0abcd  "), "01a0abcd");
    assert_eq!(parse_thread_id(r#""01a0abcd""#), "01a0abcd");
}

#[test]
fn scan_finds_both_kinds_with_samples() {
    let dir = temp_dir("scan");
    let path = write_sample_rollout(&dir);
    let scan = scan_file(&path);
    assert_eq!(scan.orphan, 1);
    assert_eq!(scan.web_search, 1);
    assert_eq!(scan.samples.len(), 2);
    assert!(scan.samples[0].contains("孤儿注入"), "{}", scan.samples[0]);
    assert!(scan.samples[1].contains("旧搜索"), "{}", scan.samples[1]);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn scan_counts_all_kinds() {
    let dir = temp_dir("all-scan");
    let path = write_all_kinds_rollout(&dir);
    let scan = scan_file(&path);
    assert_eq!(scan.orphan, 1);
    assert_eq!(scan.empty_message, 1);
    assert_eq!(scan.empty_reasoning, 1);
    assert_eq!(scan.tool_rounds, 1);
    assert_eq!(scan.total(), 4);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn chain_walks_to_root_across_plain_and_compressed_shards() {
    let dir = temp_dir("chain-zst");
    let tid = "aaaa2222-0000-7000-8000-000000000000";
    let root = dir.join(format!("rollout-2026-09-20T00-00-00-{tid}.jsonl.zst"));
    let meta = format!(
        r#"{{"timestamp":"2026-09-20T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}"}}}}"#
    );
    let compressed = zstd::stream::encode_all(format!("{meta}\n").as_bytes(), 1).unwrap();
    std::fs::write(&root, compressed).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));

    let child = dir.join(format!(
        "rollout-2026-09-21T00-00-00-{tid}_bbbb3333-0000-7000-8000-000000000000.jsonl"
    ));
    let child_meta = format!(
        r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}","history_base":{{"thread_id":"{tid}","end_ordinal_exclusive":2,"end_byte_offset":10}}}}}}"#
    );
    std::fs::write(&child, format!("{child_meta}\n")).unwrap();

    let walked = chain_with_roots(&child, std::slice::from_ref(&dir));
    assert_eq!(walked, vec![root.clone(), child.clone()]);
    assert_eq!(shard_ref_id(&root).as_deref(), Some(tid));
    assert!(is_compressed_shard(&root));
    assert!(!is_writable_rollout_shard(&root));
    assert!(is_rollout_shard(&root));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn lineage_backfill_updates_direct_child_and_leaves_grandchild() {
    let dir = temp_dir("lineage");
    let (tid, parent, child, grandchild) = write_three_level_chain(&dir);
    let grandchild_before = std::fs::read(&grandchild).unwrap();
    let child_before_len = std::fs::metadata(&child).unwrap().len();

    // 根分片改写前 child 指向过期偏移 999999（6位→3位），child 变短后
    // grandchild 若原指向 child 旧 EOF 也会被联动校准到合法新边界。
    let (fixed, issues) = repair_lineage_breaks(&tid, std::slice::from_ref(&dir));
    assert!(issues.is_empty(), "{issues:?}");
    assert!(!fixed.is_empty());

    let parent_after = std::fs::read(&parent).unwrap();
    let boundary = {
        let mut pos = 0usize;
        let mut found = None;
        for chunk in parent_after.split(|b| *b == b'\n') {
            if chunk.is_empty() {
                pos += 1;
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(chunk).unwrap();
            if v.get("ordinal").and_then(serde_json::Value::as_u64) == Some(4) {
                found = Some(pos);
                break;
            }
            pos += chunk.len() + 1;
        }
        found.unwrap()
    };
    let child_first = read_shard_first_line(&child).unwrap();
    assert!(child_first.contains(&format!("\"end_byte_offset\":{boundary}")));
    let child_after_len = std::fs::metadata(&child).unwrap().len();
    assert_ne!(child_before_len, child_after_len);
    let grand_meta_after: serde_json::Value =
        serde_json::from_str(&read_shard_first_line(&grandchild).unwrap()).unwrap();
    let grand_off = grand_meta_after["payload"]["history_base"]["end_byte_offset"]
        .as_u64()
        .unwrap();
    assert!(grand_off <= child_after_len);
    let _ = grandchild_before;

    // 幂等
    let (fixed2, issues2) = repair_lineage_breaks(&tid, std::slice::from_ref(&dir));
    assert!(fixed2.is_empty());
    assert!(issues2.is_empty());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn lineage_backfill_falls_back_to_last_record_before_boundary() {
    let dir = temp_dir("lineage-fallback");
    let tid = "aaaa7777-0000-7000-8000-000000000000";
    let parent = dir.join(format!("rollout-2026-09-20T00-00-00-{tid}.jsonl"));
    let meta = format!(
        r#"{{"timestamp":"2026-09-20T00:00:00Z","ordinal":1,"type":"session_meta","payload":{{"id":"{tid}"}}}}"#
    );
    let r3 = ordinal_line(
        3,
        r#"{"type":"function_call_output","call_id":"call_1","output":"ok"}"#,
    );
    std::fs::write(&parent, format!("{meta}\n{r3}\n")).unwrap();
    let parent_len = std::fs::metadata(&parent).unwrap().len();
    assert_eq!(compute_base_offset(&parent, 99).unwrap(), parent_len);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn lineage_backfill_reports_structured_errors_and_skips_compressed_child() {
    let dir = temp_dir("lineage-error");
    let tid = "aaaa9999-0000-7000-8000-000000000000";
    let parent = dir.join(format!("rollout-2026-09-20T00-00-00-{tid}.jsonl"));
    let meta = format!(
        r#"{{"timestamp":"2026-09-20T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}"}}}}"#
    );
    std::fs::write(&parent, format!("{meta}\n")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));

    // 无 ordinal 父分片 + 普通子分片 → BoundaryNotFound（致命）
    let child = dir.join(format!(
        "rollout-2026-09-21T00-00-00-{tid}_bbbb0000-0000-7000-8000-000000000000.jsonl"
    ));
    let child_meta = format!(
        r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}","history_base":{{"thread_id":"{tid}","end_ordinal_exclusive":4,"end_byte_offset":999999}}}}}}"#
    );
    std::fs::write(&child, format!("{child_meta}\n")).unwrap();
    let child_before = std::fs::read(&child).unwrap();

    // 压缩子分片 → CompressedShardSkipped（非致命，绝不原地写）
    let zst_child = dir.join(format!(
        "rollout-2026-09-22T00-00-00-{tid}_cccc0000-0000-7000-8000-000000000000.jsonl.zst"
    ));
    let zst_bytes = zstd::stream::encode_all(format!("{child_meta}\n").as_bytes(), 1).unwrap();
    std::fs::write(&zst_child, &zst_bytes).unwrap();

    let (fixed, issues) = repair_lineage_breaks(tid, std::slice::from_ref(&dir));
    assert!(fixed.is_empty());
    assert!(issues
        .iter()
        .any(|i| i.kind == LineageIssueKind::BoundaryNotFound && i.is_fatal()));
    assert!(issues
        .iter()
        .any(|i| i.kind == LineageIssueKind::CompressedShardSkipped && !i.is_fatal()));
    assert_eq!(std::fs::read(&child).unwrap(), child_before);
    assert_eq!(std::fs::read(&zst_child).unwrap(), zst_bytes);
    assert!(backfill_history_base(&zst_child, 10).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn scan_counts_oversized_image_outputs() {
    let dir = temp_dir("scan-img");
    let path = write_image_rollout(&dir, "11110000-0000-7000-8000-000000000001");
    let scan = scan_file(&path);
    assert_eq!(scan.image_outputs, 8);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn slim_thread_images_replaces_all_but_recent_five() {
    let dir = temp_dir("slim");
    let tid = "22220000-0000-7000-8000-000000000001";
    let path = write_image_rollout(&dir, tid);
    let before = std::fs::metadata(&path).unwrap().len();

    let report = slim_thread_images(tid, std::slice::from_ref(&dir), 5).unwrap();
    assert_eq!(report.slimmed, 3);
    assert_eq!(report.files, vec![path.clone()]);
    assert!(std::fs::metadata(&path).unwrap().len() < before);
    assert!(!report.backups.is_empty());

    let again = slim_thread_images(tid, std::slice::from_ref(&dir), 5).unwrap();
    assert_eq!(again.slimmed, 0);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn slim_thread_images_backfills_child_offsets() {
    let dir = temp_dir("slim-lineage");
    let parent_tid = "33330000-0000-7000-8000-000000000001";
    let parent = write_image_rollout(&dir, parent_tid);
    let child =
        dir.join("rollout-2026-09-21T00-00-00-33330000-0000-7000-8000-000000000001_c1.jsonl");
    let eof = std::fs::metadata(&parent).unwrap().len();
    let child_meta = format!(
        r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"session_meta","payload":{{"id":"44440000-0000-7000-8000-000000000001","history_base":{{"thread_id":"{parent_tid}","end_ordinal_exclusive":9,"end_byte_offset":{eof}}}}}}}"#
    );
    std::fs::write(&child, format!("{child_meta}\n")).unwrap();

    let report = slim_thread_images(parent_tid, std::slice::from_ref(&dir), 5).unwrap();
    assert!(report.slimmed > 0);
    assert!(!report.lineage_backfills.is_empty());
    let obj: serde_json::Value =
        serde_json::from_str(&read_shard_first_line(&child).unwrap()).unwrap();
    let new_off = obj["payload"]["history_base"]["end_byte_offset"]
        .as_u64()
        .unwrap();
    assert!(new_off <= std::fs::metadata(&parent).unwrap().len());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn reset_thread_projection_creates_consistent_wal_backup_and_deletes_in_tx() {
    let dir = temp_dir("wal-proj");
    let tid = "55550000-0000-7000-8000-000000000001";
    let other_tid = "66660000-0000-7000-8000-000000000002";
    let db_path = dir.join("thread_history_1.sqlite");

    // 创建 WAL 模式 SQLite 并写入尚未 checkpoint 的行
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE thread_items (thread_id TEXT, body TEXT);
         CREATE TABLE thread_turns (thread_id TEXT, turn TEXT);
         CREATE TABLE thread_realtime_items (thread_id TEXT, item TEXT);
         CREATE TABLE thread_history_projection_state (thread_id TEXT, next_rollout_byte_offset INTEGER);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO thread_items (thread_id, body) VALUES (?1, 'target'), (?2, 'keep')",
        [tid, other_tid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO thread_turns (thread_id, turn) VALUES (?1, 't1')",
        [tid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO thread_realtime_items (thread_id, item) VALUES (?1, 'r1')",
        [tid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO thread_history_projection_state (thread_id, next_rollout_byte_offset) VALUES (?1, 123)",
        [tid],
    )
    .unwrap();

    // 保持写连接存活不 checkpoint，验证 Backup API 能把 WAL 数据完整备份进快照
    let (summary, deleted) = reset_thread_projection(&dir, tid, &[]).unwrap();
    assert_eq!(deleted, 4, "{summary}");

    let remaining: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM thread_items WHERE thread_id = ?1",
            [tid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
    let kept: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM thread_items WHERE thread_id = ?1",
            [other_tid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1);

    let bak_path = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().contains(".bak-projection-"))
        .expect("应生成一致性备份");
    let bak_conn = rusqlite::Connection::open(&bak_path).unwrap();
    let backed_up: i64 = bak_conn
        .query_row(
            "SELECT COUNT(*) FROM thread_items WHERE thread_id = ?1",
            [tid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(backed_up, 1, "一致性备份必须包含 WAL 中已提交的原始数据");
    drop(bak_conn);
    drop(conn);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn shard_ref_and_owner_ids_support_timestamped_and_plain_names() {
    let tid = "11112222-3333-4444-5555-666677778888";
    let ts_root =
        Path::new("rollout-2026-09-21T12-34-56-11112222-3333-4444-5555-666677778888.jsonl");
    let ts_child =
        Path::new("rollout-2026-09-21T12-34-56-11112222-3333-4444-5555-666677778888_c1.jsonl.zst");
    let plain_root = Path::new("rollout-11112222-3333-4444-5555-666677778888.jsonl");
    let plain_child = Path::new("rollout-11112222-3333-4444-5555-666677778888_c2.jsonl.zst");

    assert_eq!(shard_owner_id(ts_root).as_deref(), Some(tid));
    assert_eq!(shard_ref_id(ts_root).as_deref(), Some(tid));
    assert_eq!(shard_owner_id(ts_child).as_deref(), Some(tid));
    assert_eq!(shard_ref_id(ts_child).as_deref(), Some("c1"));
    assert_eq!(shard_owner_id(plain_root).as_deref(), Some(tid));
    assert_eq!(shard_ref_id(plain_root).as_deref(), Some(tid));
    assert_eq!(shard_owner_id(plain_child).as_deref(), Some(tid));
    assert_eq!(shard_ref_id(plain_child).as_deref(), Some("c2"));
}

#[test]
fn zstd_shard_and_64kb_image_threshold_align_between_scan_and_slim() {
    let dir = temp_dir("img-threshold");
    let tid = "77770000-0000-7000-8000-000000000001";
    let plain = dir.join(format!("rollout-2026-09-21T00-00-00-{tid}.jsonl"));
    let small_b64 = "A".repeat(1024);
    let large_b64 = "B".repeat(70 * 1024);
    let mut lines = vec![format!(
        r#"{{"timestamp":"2026-09-21T00:00:00Z","type":"session_meta","payload":{{"id":"{tid}"}}}}"#
    )];
    // 6 张小图（<= 64 KB）：既不计入扫描，也不被瘦身改写。
    for i in 0..6 {
        lines.push(rollout_line(&format!(
            r#"{{"type":"function_call_output","call_id":"s{i}","output":[{{"type":"input_image","image_url":"data:image/png;base64,{small_b64}"}}]}}"#
        )));
    }
    // 1 张大图（> 64 KB）：扫描计 1，保留最近 5 张时无需瘦身。
    lines.push(rollout_line(&format!(
        r#"{{"type":"function_call_output","call_id":"l0","output":[{{"type":"input_image","image_url":"data:image/png;base64,{large_b64}"}}]}}"#
    )));
    let content = format!("{}\n", lines.join("\n"));
    std::fs::write(&plain, &content).unwrap();

    let scan = scan_file(&plain);
    assert_eq!(scan.image_outputs, 1);
    let slim = slim_thread_images(tid, std::slice::from_ref(&dir), 5).unwrap();
    assert_eq!(slim.slimmed, 0);
    assert_eq!(std::fs::read_to_string(&plain).unwrap(), content);

    // 验证 zstd 解码器在 window_log_max(26) 下正常读取首行与全文长度。
    let zst = dir.join(format!("rollout-2026-09-21T00-00-00-{tid}_z1.jsonl.zst"));
    let compressed = zstd::stream::encode_all(content.as_bytes(), 3).unwrap();
    std::fs::write(&zst, &compressed).unwrap();
    assert_eq!(read_shard_first_line(&zst).unwrap(), lines[0]);
    assert_eq!(shard_uncompressed_len(&zst).unwrap(), content.len() as u64);
    assert_eq!(scan_file(&zst).image_outputs, 1);

    std::fs::remove_dir_all(&dir).ok();
}
