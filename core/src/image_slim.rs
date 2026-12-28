//! 离线图片瘦身增强：按页只读预览（本地缩略图）与按显式选择入队/执行。
//!
//! 边界：预览全程只读；不接收前端路径、分片名或原始 base64；`image_id` 与 `shard_ref`
//! 均为不含本机路径的 opaque 标识；缩略图在 Rust 本地解码生成（约 256px、单张 < 64 KB），
//! 且只解码当前分页的图片。实际改写复用 `repair` 的备份、血缘回填与投影重置原语。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::repair::{
    collect_thread_files, hash_shard_files, image_entry_of_line, image_id_for, is_compressed_shard,
    is_writable_rollout_shard, read_shard_text_limited, shard_short_ref, MAX_SHARD_READ_BYTES,
};

const THUMB_MAX_SIDE: u32 = 256;
/// 原始 JPEG 目标上限：base64 后连同 `data:image/jpeg;base64,` 前缀也小于 64 KB。
const THUMB_RAW_TARGET_MAX: usize = 47 * 1024;
/// 单张源图参与完整解码的上限（64 MB），超出时返回占位缩略图，不放大内存峰值。
const MAX_DECODE_INPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_B64_CHARS: usize = MAX_DECODE_INPUT_BYTES * 4 / 3 + 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageSlimAction {
    Slim,
    Keep,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadImageItem {
    pub image_id: String,
    pub shard_ref: String,
    pub timestamp: Option<String>,
    pub mime: String,
    pub byte_size: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub thumbnail_data_url: String,
    pub default_action: ImageSlimAction,
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadImagesPage {
    pub thread_id: String,
    pub items: Vec<ThreadImageItem>,
    pub next_cursor: Option<String>,
    pub source_fingerprint: String,
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageSlimOverride {
    pub image_id: String,
    pub action: ImageSlimAction,
}

/// 持久化在队列中的最终逐图选择（`slim_image_ids` 之外的图片均保留）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageSlimSelection {
    pub source_fingerprint: String,
    pub slim_image_ids: Vec<String>,
}

pub(crate) struct ResolvedImageSelection {
    pub thread_id: String,
    pub title: Option<String>,
    pub project: Option<String>,
    pub source_fingerprint: String,
    pub slim_image_ids: Vec<String>,
}

struct Draft {
    image_id: String,
    shard_ref: String,
    shard_index: usize,
    line_index: usize,
    part_index: usize,
    timestamp: Option<String>,
    over_threshold: bool,
    default_action: ImageSlimAction,
    writable: bool,
}

struct Catalog {
    thread_id: String,
    files: Vec<PathBuf>,
    drafts: Vec<Draft>,
    source_fingerprint: String,
    report_writable: bool,
    title: Option<String>,
    project: Option<String>,
}

/// O(1) 只读查询线程的归档/审查标记与展示标题/项目，避免为分页反复全库盘点。
fn thread_db_info(codex_home: &Path, tid: &str) -> (bool, Option<String>) {
    let db_path = crate::codex_paths::state_db_path(codex_home);
    if !db_path.is_file() {
        return (false, None);
    }
    let Ok(conn) =
        rusqlite::Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return (false, None);
    };
    conn.query_row(
        "SELECT archived, thread_source, title FROM threads WHERE id = ?1",
        [tid],
        |r| {
            let archived = r
                .get::<_, Option<i64>>(0)
                .ok()
                .flatten()
                .is_some_and(|v| v != 0);
            let source = r.get::<_, Option<String>>(1).ok().flatten();
            let title = r.get::<_, Option<String>>(2).ok().flatten();
            let blocked =
                archived || source.as_deref() == Some(crate::model_repair::GUARDIAN_REVIEW_SOURCE);
            Ok((blocked, title))
        },
    )
    .unwrap_or((false, None))
}

fn build_catalog(codex_home: &Path, thread_id: &str) -> Result<Catalog, String> {
    let raw = crate::repair::parse_thread_id(thread_id);
    let tid = uuid::Uuid::parse_str(&raw)
        .map_err(|_| "任务 ID 格式无效".to_string())?
        .to_string();
    let roots = crate::codex_paths::all_sessions_dirs(codex_home);
    let files = collect_thread_files(&roots, &tid);
    if files.is_empty() {
        return Err("未找到该任务的会话分片".to_string());
    }
    let source_fingerprint = hash_shard_files(&files)?;
    let (blocked, title) = thread_db_info(codex_home, &tid);
    let has_zst = files.iter().any(|p| is_compressed_shard(p));
    let sessions_root = crate::codex_paths::sessions_dir(codex_home);

    let mut drafts = Vec::new();
    for (shard_index, path) in files.iter().enumerate() {
        let shard_writable = is_writable_rollout_shard(path) && path.starts_with(&sessions_root);
        let shard_ref = shard_short_ref(path);
        let text = read_shard_text_limited(path, MAX_SHARD_READ_BYTES)
            .map_err(|_| "读取分片失败".to_string())?;
        for (line_index, line) in text.split_inclusive('\n').enumerate() {
            let Some((payload, timestamp)) = image_entry_of_line(line) else {
                continue;
            };
            let over_threshold = line.len() > crate::codex_paths::MIN_SLIMMABLE_IMAGE_LINE_BYTES;
            let Some(parts) = payload.get("output").and_then(Value::as_array) else {
                continue;
            };
            for (part_index, part) in parts.iter().enumerate() {
                if part.get("type").and_then(Value::as_str) != Some("input_image") {
                    continue;
                }
                drafts.push(Draft {
                    image_id: image_id_for(&shard_ref, line_index, part_index),
                    shard_ref: shard_ref.clone(),
                    shard_index,
                    line_index,
                    part_index,
                    timestamp: timestamp.clone(),
                    over_threshold,
                    default_action: ImageSlimAction::Keep,
                    writable: shard_writable,
                });
            }
        }
    }

    // 默认规则复用当前瘦身语义：超过阈值（64 KB 行）的旧图中除最近 N 张外默认 slim，
    // 最近 N 张与未达阈值图片默认 keep。
    let eligible: Vec<usize> = drafts
        .iter()
        .enumerate()
        .filter(|(_, d)| d.over_threshold)
        .map(|(i, _)| i)
        .collect();
    let slim_n = eligible
        .len()
        .saturating_sub(crate::config::DEFAULT_IMAGE_SLIM_KEEP_RECENT);
    for idx in &eligible[..slim_n] {
        drafts[*idx].default_action = ImageSlimAction::Slim;
    }

    let report_writable =
        !has_zst && !blocked && !drafts.is_empty() && drafts.iter().all(|d| d.writable);
    Ok(Catalog {
        thread_id: tid,
        files,
        drafts,
        source_fingerprint,
        report_writable,
        title,
        project: None,
    })
}

fn encode_jpeg_thumbnail(img: &image::DynamicImage, side: u32, quality: u8) -> Option<String> {
    let scaled = img.thumbnail(side, side);
    let rgb = scaled.to_rgb8();
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode_image(&rgb).ok()?;
    Some(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&buf)
    ))
}

fn fallback_thumb_url() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| {
        let solid = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            32,
            32,
            image::Rgb([64, 72, 80]),
        ));
        encode_jpeg_thumbnail(&solid, 32, 50)
            .unwrap_or_else(|| "data:image/png;base64,".to_string())
    })
}

fn thumbnail_for(bytes: Option<&[u8]>) -> (Option<u32>, Option<u32>, String) {
    if let Some(bytes) = bytes.filter(|b| b.len() <= MAX_DECODE_INPUT_BYTES) {
        if let Ok(img) = image::load_from_memory(bytes) {
            let (w, h) = (img.width(), img.height());
            let candidates = [
                (THUMB_MAX_SIDE, 80u8),
                (THUMB_MAX_SIDE, 60),
                (THUMB_MAX_SIDE, 40),
                (THUMB_MAX_SIDE, 25),
                (128, 40),
                (64, 40),
            ];
            for (side, q) in candidates {
                if let Some(url) = encode_jpeg_thumbnail(&img, side, q) {
                    if url.len() <= THUMB_RAW_TARGET_MAX * 4 / 3 + 64 {
                        return (Some(w), Some(h), url);
                    }
                }
            }
        }
    }
    (None, None, fallback_thumb_url().to_string())
}

/// 解析 data URL 的 mime 与 base64 字节；超大 base64 不实际解码，只估算字节数。
fn decode_image_url(url: &str) -> (String, Option<Vec<u8>>, u64) {
    if let Some(rest) = url.strip_prefix("data:") {
        if let Some((meta, b64)) = rest.split_once(";base64,") {
            let mime = meta
                .split(';')
                .next()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .unwrap_or("image/png")
                .to_string();
            let est = (b64.trim().len() as u64 * 3) / 4;
            if b64.len() > MAX_B64_CHARS {
                return (mime, None, est);
            }
            return match base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                Ok(bytes) => {
                    let n = bytes.len() as u64;
                    (mime, Some(bytes), n)
                }
                Err(_) => (mime, None, est),
            };
        }
    }
    let est = (url.trim().len() as u64 * 3) / 4;
    if url.len() > MAX_B64_CHARS {
        return ("image/png".to_string(), None, est);
    }
    match base64::engine::general_purpose::STANDARD.decode(url.trim()) {
        Ok(bytes) => {
            let n = bytes.len() as u64;
            ("image/png".to_string(), Some(bytes), n)
        }
        Err(_) => ("image/png".to_string(), None, est),
    }
}

fn image_url_at_part(line: &str, target_part_index: usize) -> Option<String> {
    let record = serde_json::from_str::<Value>(line).ok()?;
    let parts = record.get("payload")?.get("output")?.as_array()?;
    let part = parts.get(target_part_index)?;
    if part.get("type").and_then(Value::as_str) != Some("input_image") {
        return None;
    }
    part.get("image_url")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// 只读分页列出线程中 `function_call_output` 的 `input_image` 图片（父→子、行序、part 序）。
///
/// 只有当前分页的图片会被 base64 与图像解码；缩略图单张 data URL < 64 KB。
pub fn list_thread_images(
    codex_home: &Path,
    thread_id: &str,
    cursor: Option<&str>,
    page_size: Option<u32>,
) -> Result<ThreadImagesPage, String> {
    let catalog = build_catalog(codex_home, thread_id)?;
    let size = page_size.unwrap_or(12).clamp(1, 24) as usize;
    let offset = match cursor.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.parse::<usize>().map_err(|_| "分页游标无效".to_string())?,
        None => 0,
    };
    let start = offset.min(catalog.drafts.len());
    let end = start.saturating_add(size).min(catalog.drafts.len());

    // 按分片分组页内位置，每片只读一次文本，且只解码页内这些图片。
    let mut by_shard: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for idx in start..end {
        by_shard
            .entry(catalog.drafts[idx].shard_index)
            .or_default()
            .push(idx);
    }
    let mut rendered: Vec<Option<ThreadImageItem>> =
        std::iter::repeat_with(|| None).take(end - start).collect();
    for (shard_index, indices) in by_shard {
        let text = read_shard_text_limited(&catalog.files[shard_index], MAX_SHARD_READ_BYTES)
            .map_err(|_| "读取分片失败".to_string())?;
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        for idx in indices {
            let d = &catalog.drafts[idx];
            let url = lines
                .get(d.line_index)
                .and_then(|line| image_url_at_part(line, d.part_index));
            let (mime, decoded, byte_size) = match url.as_deref() {
                Some(u) => decode_image_url(u),
                None => ("image/png".to_string(), None, 0),
            };
            let (width, height, thumbnail_data_url) = thumbnail_for(decoded.as_deref());
            drop(decoded);
            rendered[idx - start] = Some(ThreadImageItem {
                image_id: d.image_id.clone(),
                shard_ref: d.shard_ref.clone(),
                timestamp: d.timestamp.clone(),
                mime,
                byte_size,
                width,
                height,
                thumbnail_data_url,
                default_action: d.default_action,
                writable: d.writable,
            });
        }
    }
    let items = rendered.into_iter().flatten().collect::<Vec<_>>();
    let next_cursor = if end < catalog.drafts.len() {
        Some(end.to_string())
    } else {
        None
    };
    Ok(ThreadImagesPage {
        thread_id: catalog.thread_id,
        items,
        next_cursor,
        source_fingerprint: catalog.source_fingerprint,
        writable: catalog.report_writable,
    })
}

/// 在入队前基于最新磁盘状态重算默认动作并应用稀疏 overrides；任何不一致 fail closed 返回 Err。
pub(crate) fn resolve_image_selection(
    codex_home: &Path,
    thread_id: &str,
    source_fingerprint: &str,
    overrides: &[ImageSlimOverride],
) -> Result<ResolvedImageSelection, String> {
    let catalog = build_catalog(codex_home, thread_id)?;
    if catalog.source_fingerprint != source_fingerprint.trim() {
        return Err("分片内容已变化，请重新加载图片预览后再提交".to_string());
    }
    if !catalog.report_writable {
        return Err("该任务图片不可原地写入（含压缩分片、归档/审查任务或无图片）".to_string());
    }
    let valid_ids: HashSet<&str> = catalog.drafts.iter().map(|d| d.image_id.as_str()).collect();
    let mut chosen: HashMap<&str, ImageSlimAction> = HashMap::new();
    for ov in overrides {
        let id = ov.image_id.as_str();
        if !valid_ids.contains(id) {
            return Err("包含无效的图片标识，请刷新预览后重试".to_string());
        }
        if chosen.insert(id, ov.action).is_some() {
            return Err("同一图片存在重复选择".to_string());
        }
    }
    let slim_image_ids = catalog
        .drafts
        .iter()
        .filter(|d| {
            chosen
                .get(d.image_id.as_str())
                .copied()
                .unwrap_or(d.default_action)
                == ImageSlimAction::Slim
        })
        .map(|d| d.image_id.clone())
        .collect();
    Ok(ResolvedImageSelection {
        thread_id: catalog.thread_id,
        title: catalog.title,
        project: catalog.project,
        source_fingerprint: catalog.source_fingerprint,
        slim_image_ids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auto_repair::AutoRepair;
    use base64::Engine;

    fn noise_png(seed: u32, w: u32, h: u32) -> (String, usize) {
        let mut img = image::RgbImage::new(w, h);
        let mut st = seed.wrapping_mul(2654435761).max(1);
        for px in img.pixels_mut() {
            let mut ch = [0u8; 3];
            for c in &mut ch {
                st ^= st << 13;
                st ^= st >> 17;
                st ^= st << 5;
                *c = st as u8;
            }
            *px = image::Rgb(ch);
        }
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let raw = buf.into_inner();
        let len = raw.len();
        (
            format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(&raw)
            ),
            len,
        )
    }

    fn noise_jpeg(seed: u32, w: u32, h: u32) -> (String, usize) {
        let mut img = image::RgbImage::new(w, h);
        let mut st = seed.wrapping_mul(2246822519).max(1);
        for px in img.pixels_mut() {
            st ^= st << 13;
            st ^= st >> 17;
            st ^= st << 5;
            *px = image::Rgb([st as u8, (st >> 9) as u8, (st >> 17) as u8]);
        }
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Jpeg)
            .unwrap();
        let raw = buf.into_inner();
        let len = raw.len();
        (
            format!(
                "data:image/jpeg;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(&raw)
            ),
            len,
        )
    }

    fn img_line(ordinal: usize, url: &str, ts: &str) -> String {
        serde_json::json!({
            "timestamp": ts, "ordinal": ordinal, "type": "response_item",
            "payload": {
                "type": "function_call_output", "call_id": format!("c{ordinal}"),
                "output": [{ "type": "input_image", "image_url": url }]
            }
        })
        .to_string()
            + "\n"
    }

    fn setup_home() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, String) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("codex-home");
        let data_dir = tmp.path().join("cxs-data");
        let cwd = tmp.path().join("work");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        let tid = uuid::Uuid::new_v4().to_string();
        let conn = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, archived INTEGER, thread_source TEXT, title TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO threads VALUES (?1, 0, 'user', '合成任务标题')",
            [&tid],
        )
        .unwrap();
        (tmp, home, data_dir, cwd, tid)
    }

    use std::fs;

    fn assert_thumb_ok(item: &ThreadImageItem) {
        assert!(item
            .thumbnail_data_url
            .starts_with("data:image/jpeg;base64,"));
        assert!(item.thumbnail_data_url.len() <= 64 * 1024);
        let b64 = item.thumbnail_data_url.split_once(",").unwrap().1;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        let thumb = image::load_from_memory(&bytes).unwrap();
        assert!(thumb.width().max(thumb.height()) <= 256);
        assert!(thumb.width() >= 1 && thumb.height() >= 1);
        assert!(!item.image_id.contains('/') && !item.image_id.contains('\\'));
        assert!(!item.image_id.contains("rollout"));
        assert_eq!(item.shard_ref.len(), 16);
    }

    #[test]
    fn pagination_stable_thumbnails_bounded_default_rule_and_no_base64_leak() {
        let (_tmp, home, _data_dir, _cwd, tid) = setup_home();
        let shard = home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        let mut content = format!(
            "{}\n",
            serde_json::json!({"type":"session_meta","ordinal":0,"payload":{"id":tid}})
        );
        let mut expected_bytes = Vec::new();
        for i in 0..26u32 {
            let (url, n) = noise_png(100 + i, 200, 200);
            let line = img_line((i + 1) as usize, &url, "2026-01-01T00:00:01Z");
            assert!(line.len() > crate::codex_paths::MIN_SLIMMABLE_IMAGE_LINE_BYTES);
            expected_bytes.push((n, "image/png".to_string(), Some(200u32), Some(200u32)));
            content.push_str(&line);
        }
        for j in 0..2u32 {
            let (url, n) = noise_jpeg(500 + j, 90, 60);
            let line = img_line(30 + j as usize, &url, "2026-01-01T00:00:02Z");
            expected_bytes.push((n, "image/jpeg".to_string(), Some(90), Some(60)));
            content.push_str(&line);
        }
        let (small_url, small_n) = noise_png(999, 16, 16);
        content.push_str(&img_line(40, &small_url, "2026-01-01T00:00:03Z"));
        expected_bytes.push((small_n, "image/png".to_string(), Some(16), Some(16)));
        fs::write(&shard, &content).unwrap();

        // 默认 pageSize=12，分页遍历稳定且不重复。
        let p1 = list_thread_images(&home, &tid, None, None).unwrap();
        assert_eq!(p1.items.len(), 12);
        assert!(p1.next_cursor.is_some());
        assert!(p1.writable);
        assert_eq!(p1.thread_id, tid);

        let mut all = p1.items.clone();
        let mut cursor = p1.next_cursor.clone();
        let mut pages = 1;
        while let Some(c) = cursor {
            let p = list_thread_images(&home, &tid, Some(&c), None).unwrap();
            assert_eq!(p.source_fingerprint, p1.source_fingerprint);
            cursor = p.next_cursor.clone();
            all.extend(p.items);
            pages += 1;
            assert!(pages < 10);
        }
        assert_eq!(all.len(), expected_bytes.len());
        assert_eq!(all.len(), 29);
        let uniq: HashSet<&str> = all.iter().map(|i| i.image_id.as_str()).collect();
        assert_eq!(uniq.len(), all.len());

        for (idx, item) in all.iter().enumerate() {
            assert_thumb_ok(item);
            let (n, ref mime, w, h) = &expected_bytes[idx];
            assert_eq!(item.byte_size, *n as u64);
            assert_eq!(&item.mime, mime);
            assert_eq!(item.width, *w);
            assert_eq!(item.height, *h);
            assert!(item.writable);
        }
        // 26 张超阈值大图 -> 前 21 张默认 slim，最后 5 张及后续 JPEG/小图默认 keep。
        let slim_cnt = all
            .iter()
            .filter(|i| i.default_action == ImageSlimAction::Slim)
            .count();
        assert_eq!(slim_cnt, 21);
        for (i, item) in all.iter().enumerate() {
            let expected = if i < 21 {
                ImageSlimAction::Slim
            } else {
                ImageSlimAction::Keep
            };
            assert_eq!(
                item.default_action, expected,
                "default_action mismatch at {i}"
            );
        }
        assert_eq!(all[0].timestamp.as_deref(), Some("2026-01-01T00:00:01Z"));

        // 重复全量拉取顺序完全一致；pageSize 上限 24；不泄漏原始 base64。
        let again = list_thread_images(&home, &tid, None, Some(100)).unwrap();
        assert_eq!(again.items.len(), 24);
        assert_eq!(
            again.items.iter().map(|i| &i.image_id).collect::<Vec<_>>(),
            all[..24].iter().map(|i| &i.image_id).collect::<Vec<_>>()
        );
        let json = serde_json::to_string(&again).unwrap();
        let first_raw_line = fs::read_to_string(&shard)
            .unwrap()
            .lines()
            .nth(1)
            .unwrap()
            .to_string();
        let mid_slice = &first_raw_line[5000..5064];
        assert!(
            !json.contains(mid_slice),
            "预览响应不得包含原图 base64 片段"
        );
        assert!(!json.contains(&home.to_string_lossy().into_owned()));

        // 非法游标返回固定错误（不含路径）。
        let err = list_thread_images(&home, &tid, Some("abc"), None).unwrap_err();
        assert!(!err.contains(&home.to_string_lossy().into_owned()));
        assert!(err.contains("游标"));
    }

    #[test]
    fn zst_preview_readonly_and_enqueue_validation_fail_closed() {
        let (_tmp, home, data_dir, _cwd, tid) = setup_home();
        let qfile = data_dir.join("auto-repair-queue.json");
        let (url, _n) = noise_png(7, 200, 200);

        // 1) 纯 .zst 分片：可预览缩略图，但 item.writable=false 且整体 writable=false，入队 fail closed。
        let zst_path = home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl.zst"));
        let ztext = format!(
            "{}\n{}{}",
            serde_json::json!({"type":"session_meta","payload":{"id":tid}}),
            img_line(1, &url, "2026-01-01T00:00:01Z"),
            img_line(2, &url, "2026-01-01T00:00:02Z")
        );
        fs::write(
            &zst_path,
            zstd::stream::encode_all(ztext.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        let zp = list_thread_images(&home, &tid, None, None).unwrap();
        assert_eq!(zp.items.len(), 2);
        for it in &zp.items {
            assert_thumb_ok(it);
            assert!(!it.writable);
        }
        assert!(!zp.writable, ".zst 报告 writable 必须为 false");
        let mut ar = AutoRepair::load(&data_dir);
        let ov_slim = vec![ImageSlimOverride {
            image_id: zp.items[0].image_id.clone(),
            action: ImageSlimAction::Slim,
        }];
        assert!(ar
            .enqueue_image_slim_selection(&home, &tid, &zp.source_fingerprint, &ov_slim)
            .is_err());
        assert!(!qfile.exists(), "压缩分片不可写入队失败且不得写队列文件");

        // 2) 混合 plain + zst：整体 writable 仍为 false。
        let plain_path = home
            .join("sessions")
            .join(format!("rollout-2026-01-02T00-00-00-{tid}_p2.jsonl"));
        fs::write(&plain_path, img_line(1, &url, "2026-01-02T00:00:01Z")).unwrap();
        assert!(
            !list_thread_images(&home, &tid, None, None)
                .unwrap()
                .writable
        );

        // 3) 纯明文任务：错误指纹 / 未知 imageId / 重复 imageId / 源文件变化 全部 Err 且不写队列。
        fs::remove_file(&zst_path).unwrap();
        let p = home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{tid}_plain.jsonl"));
        let mut body = String::new();
        for i in 0..8 {
            body.push_str(&img_line(i + 1, &url, "2026-01-01T00:00:01Z"));
        }
        fs::write(&p, body).unwrap();
        let page = list_thread_images(&home, &tid, None, None).unwrap();
        assert!(page.writable);
        let known_ov = vec![ImageSlimOverride {
            image_id: page.items[0].image_id.clone(),
            action: ImageSlimAction::Keep,
        }];
        assert!(ar
            .enqueue_image_slim_selection(&home, &tid, "0000", &known_ov)
            .is_err());
        let bad_id = vec![ImageSlimOverride {
            image_id: "ffff:0:0".to_string(),
            action: ImageSlimAction::Slim,
        }];
        assert!(ar
            .enqueue_image_slim_selection(&home, &tid, &page.source_fingerprint, &bad_id)
            .is_err());
        let dup_ov = vec![known_ov[0].clone(), known_ov[0].clone()];
        assert!(ar
            .enqueue_image_slim_selection(&home, &tid, &page.source_fingerprint, &dup_ov)
            .is_err());
        // action 只允许 slim / keep。
        assert!(
            serde_json::from_str::<ImageSlimOverride>(r#"{"imageId":"a","action":"drop"}"#)
                .is_err()
        );

        // 预览后分片发生变化 -> 旧指纹拒绝。
        let mut text_now = fs::read_to_string(&p).unwrap();
        text_now.push('\n');
        fs::write(&p, text_now).unwrap();
        assert!(ar
            .enqueue_image_slim_selection(&home, &tid, &page.source_fingerprint, &[])
            .is_err());
        assert!(!qfile.exists(), "任一校验失败均不得创建队列文件");

        // 4) 无 slim 选择（把默认 slim 全部改成 keep）-> skipped/0 返回且不写队列。
        let fresh = list_thread_images(&home, &tid, None, None).unwrap();
        let all_keep: Vec<ImageSlimOverride> = fresh
            .items
            .iter()
            .map(|it| ImageSlimOverride {
                image_id: it.image_id.clone(),
                action: ImageSlimAction::Keep,
            })
            .collect();
        let rep = ar
            .enqueue_image_slim_selection(&home, &tid, &fresh.source_fingerprint, &all_keep)
            .unwrap();
        assert_eq!(rep.enqueued, 0);
        assert_eq!(rep.skipped.len(), 1);
        assert!(!qfile.exists());
        let rep_json = serde_json::to_value(&rep).unwrap();
        assert_eq!(rep_json["enqueued"].as_u64(), Some(0));
        assert!(!rep_json
            .to_string()
            .contains(&home.to_string_lossy().into_owned()));

        // 5) 无可写项（0 图片分片）：writable=false。
        let empty_tid = uuid::Uuid::new_v4().to_string();
        let empty_shard = home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{empty_tid}.jsonl"));
        fs::write(
            &empty_shard,
            format!(
                "{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":empty_tid}})
            ),
        )
        .unwrap();
        let ep = list_thread_images(&home, &empty_tid, None, None).unwrap();
        assert!(ep.items.is_empty() && !ep.writable);
    }

    #[test]
    fn selected_execution_persists_slims_only_selected_with_backup_lineage_projection() {
        let (_tmp, home, data_dir, cwd, tid) = setup_home();
        let sessions = home.join("sessions");
        let p_parent = sessions.join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        let p_child = sessions.join(format!("rollout-2026-01-01T00-05-00-{tid}_c1.jsonl"));

        let urls: Vec<String> = (0..9u32).map(|i| noise_png(900 + i, 200, 200).0).collect();
        let mut parent_text = format!(
            "{}\n",
            serde_json::json!({"timestamp":"2026-01-01T00:00:00Z","ordinal":0,"type":"session_meta","payload":{"id":tid}})
        );
        for (i, u) in urls.iter().take(4).enumerate() {
            parent_text.push_str(&img_line(i + 1, u, "2026-01-01T00:00:01Z"));
        }
        // 第 5 行放两张图（draft 4 在 output[0]，draft 5 在 output[2]），中间夹一段文本。
        parent_text.push_str(
            &serde_json::json!({
                "timestamp": "2026-01-01T00:00:05Z", "ordinal": 5, "type": "response_item",
                "payload": {
                    "type": "function_call_output", "call_id": "cmulti",
                    "output": [
                        { "type": "input_image", "image_url": urls[4] },
                        { "type": "input_text", "text": "mid-keep-text" },
                        { "type": "input_image", "image_url": urls[5] }
                    ]
                }
            })
            .to_string(),
        );
        parent_text.push('\n');
        for (i, u) in urls.iter().skip(6).enumerate() {
            parent_text.push_str(&img_line(6 + i, u, "2026-01-01T00:00:06Z"));
        }
        fs::write(&p_parent, &parent_text).unwrap();
        let orig_offset = crate::repair::compute_base_offset(&p_parent, 5).unwrap();
        let child_line = format!(
            "{}\n",
            serde_json::json!({
                "timestamp": "2026-01-01T00:05:00Z", "ordinal": 0, "type": "session_meta",
                "payload": {
                    "id": tid,
                    "history_base": {
                        "thread_id": tid,
                        "end_ordinal_exclusive": 5,
                        "end_byte_offset": orig_offset
                    }
                }
            })
        );
        fs::write(&p_child, &child_line).unwrap();

        // 投影库（同现有测试 schema），目标 tid 与另一个任务各有数据。
        let hist_db = home.join("thread_history_1.sqlite");
        {
            let conn = rusqlite::Connection::open(&hist_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE thread_items (thread_id TEXT, body TEXT);
                 CREATE TABLE thread_turns (thread_id TEXT, turn TEXT);
                 CREATE TABLE thread_realtime_items (thread_id TEXT, body TEXT);
                 CREATE TABLE thread_history_projection_state (thread_id TEXT, next_rollout_byte_offset INTEGER);",
            )
            .unwrap();
            let other = uuid::Uuid::new_v4().to_string();
            conn.execute("INSERT INTO thread_items VALUES (?1, 'x')", [&tid])
                .unwrap();
            conn.execute("INSERT INTO thread_items VALUES (?1, 'y')", [&other])
                .unwrap();
            conn.execute("INSERT INTO thread_turns VALUES (?1, 't')", [&tid])
                .unwrap();
        }

        let page = list_thread_images(&home, &tid, None, Some(24)).unwrap();
        assert_eq!(page.items.len(), 9);
        assert!(page.writable);
        // 默认 slim = drafts 0..3（items[0..4]）；override：0 与 3 改 keep，5（共享行 part_index=2）改 slim。
        let overrides = vec![
            ImageSlimOverride {
                image_id: page.items[0].image_id.clone(),
                action: ImageSlimAction::Keep,
            },
            ImageSlimOverride {
                image_id: page.items[3].image_id.clone(),
                action: ImageSlimAction::Keep,
            },
            ImageSlimOverride {
                image_id: page.items[5].image_id.clone(),
                action: ImageSlimAction::Slim,
            },
        ];
        let mut expected_slim: Vec<String> = page
            .items
            .iter()
            .filter(|it| it.default_action == ImageSlimAction::Slim)
            .map(|it| it.image_id.clone())
            .collect::<Vec<_>>()
            .into_iter()
            .filter(|id| id != &page.items[0].image_id && id != &page.items[3].image_id)
            .collect();
        expected_slim.push(page.items[5].image_id.clone());

        let mut ar = AutoRepair::load(&data_dir);
        let rep = ar
            .enqueue_image_slim_selection(&home, &tid, &page.source_fingerprint, &overrides)
            .unwrap();
        assert_eq!(rep.enqueued, 1);
        let qfile = data_dir.join("auto-repair-queue.json");
        let qbytes = fs::read(&qfile).unwrap();
        let qtext = String::from_utf8(qbytes.clone()).unwrap();
        assert!(qtext.contains("imageSlimSelections") && qtext.contains("slimImageIds"));
        assert!(!qtext.contains("data:image"));
        assert!(!qtext.contains(&home.to_string_lossy().into_owned()));

        // 重复入队幂等：第二次 enqueued=0，队列文件字节不变。
        let dup = ar
            .enqueue_image_slim_selection(&home, &tid, &page.source_fingerprint, &overrides)
            .unwrap();
        assert_eq!(dup.enqueued, 0);
        assert_eq!(dup.skipped.len(), 1);
        assert_eq!(fs::read(&qfile).unwrap(), qbytes);

        // Codex 运行中探测为 true -> 不执行，保持 Pending 且文件原样。
        let running_counts =
            ar.execute_with_probe_summary(None, &cwd, &home, &mut |_, _, _, _, _| {}, |_| true);
        assert_eq!(running_counts.done, 0);
        assert_eq!(fs::read_to_string(&p_parent).unwrap(), parent_text);
        assert_eq!(ar.queue.pending_count(), 1);

        // Codex 退出后执行 -> 只替换选中项。
        let done_counts =
            ar.execute_with_probe_summary(None, &cwd, &home, &mut |_, _, _, _, _| {}, |_| false);
        assert_eq!(done_counts.failed, 0, "执行失败：{done_counts:?}");
        assert_eq!(done_counts.done, 1);
        assert_eq!(ar.queue.pending_count(), 0);
        assert!(ar.queue.image_slim_selections.is_empty());

        let after_text = fs::read_to_string(&p_parent).unwrap();
        let lines: Vec<serde_json::Value> = after_text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // 物理行：0 meta, 1(img0), 2(img1), 3(img2), 4(img3), 5(multi img4/img5), 6,7,8(img6..8)。
        assert_eq!(
            lines[1]["payload"]["output"][0]["type"], "input_image",
            "override keep 的 img0 必须保留"
        );
        assert_eq!(
            lines[2]["payload"]["output"][0]["type"], "input_text",
            "默认 slim 的 img1 必须替换"
        );
        assert_eq!(
            lines[3]["payload"]["output"][0]["type"], "input_text",
            "默认 slim 的 img2 必须替换"
        );
        assert_eq!(
            lines[4]["payload"]["output"][0]["type"], "input_image",
            "override keep 的 img3 必须保留"
        );
        assert_eq!(
            lines[5]["payload"]["output"][0]["type"], "input_image",
            "同一行未选中的 img4 必须保留"
        );
        assert_eq!(
            lines[5]["payload"]["output"][0]["image_url"],
            serde_json::Value::String(urls[4].clone())
        );
        assert_eq!(lines[5]["payload"]["output"][1]["text"], "mid-keep-text");
        assert_eq!(
            lines[5]["payload"]["output"][2]["type"], "input_text",
            "选中的 img5 必须替换"
        );
        for l in [2usize, 3, 5] {
            let txt = lines[l]["payload"]["output"][if l == 5 { 2 } else { 0 }]["text"]
                .as_str()
                .unwrap_or("");
            assert!(txt.contains("图片输出已省略"));
        }
        for item in lines.iter().take(9).skip(6) {
            assert_eq!(item["payload"]["output"][0]["type"], "input_image");
        }

        // 父分片有字节级原内容备份（.bak-slim-*）。
        let bak_parent: Vec<PathBuf> = fs::read_dir(&sessions)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().contains(".bak-slim-"))
            })
            .collect();
        assert!(!bak_parent.is_empty(), "必须创建 .bak-slim 备份");
        assert!(bak_parent
            .iter()
            .any(|b| fs::read_to_string(b).unwrap() == parent_text));

        // 子分片血缘偏移已回填到新父内容边界，且比原偏移小；有血缘备份。
        let (base_ref, ord_excl, new_off) = crate::repair::read_history_base(&p_child).unwrap();
        assert_eq!(base_ref, tid);
        assert_eq!(ord_excl, 5);
        assert_eq!(
            new_off,
            crate::repair::compute_base_offset(&p_parent, 5).unwrap()
        );
        assert!(new_off < orig_offset, "瘦身变短后血缘偏移必须更新变小");
        assert!(fs::read_dir(&sessions)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".bak-lineage-")));

        // 投影已重置目标 tid 的行并保留其他任务行，且有一致性投影备份。
        {
            let conn = rusqlite::Connection::open(&hist_db).unwrap();
            let n_tid: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM thread_items WHERE thread_id = ?1",
                    [&tid],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n_tid, 0, "目标 tid 投影应被清空");
            let n_other: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM thread_items WHERE thread_id <> ?1",
                    [&tid],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n_other, 1, "其他任务投影不受影响");
        }
        assert!(fs::read_dir(&home)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains(".bak-projection-")));

        // 持久化队列与历史记录不含 base64，重载后选择表也已清理。
        let reloaded = AutoRepair::load(&data_dir);
        assert!(reloaded.queue.image_slim_selections.is_empty());
        let hist_file = fs::read_to_string(data_dir.join("repair-history.jsonl")).unwrap();
        assert!(hist_file.contains("图片瘦身"));
        assert!(!hist_file.contains("data:image"));
        assert!(expected_slim.iter().all(|s| !s.contains('/')));
    }

    #[test]
    fn execution_refuses_stale_fingerprint_and_ipc_shapes_match_contract() {
        let (_tmp, home, data_dir, _cwd, tid) = setup_home();
        let shard = home
            .join("sessions")
            .join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        let (url, _) = noise_png(42, 200, 200);
        let mut body = format!(
            "{}\n",
            serde_json::json!({"type":"session_meta","ordinal":0,"payload":{"id":tid}})
        );
        for i in 0..7 {
            body.push_str(&img_line(i + 1, &url, "2026-01-01T00:00:01Z"));
        }
        fs::write(&shard, &body).unwrap();
        let before = fs::read(&shard).unwrap();

        let page = list_thread_images(&home, &tid, None, None).unwrap();
        // IPC 序列化键名契约断言（camelCase，nullable 字段存在）。
        let j = serde_json::to_value(&page).unwrap();
        for k in [
            "threadId",
            "items",
            "nextCursor",
            "sourceFingerprint",
            "writable",
        ] {
            assert!(j.get(k).is_some(), "缺少字段 {k}");
        }
        let it0 = &j["items"][0];
        for k in [
            "imageId",
            "shardRef",
            "timestamp",
            "mime",
            "byteSize",
            "width",
            "height",
            "thumbnailDataUrl",
            "defaultAction",
            "writable",
        ] {
            assert!(it0.get(k).is_some(), "item 缺少字段 {k}");
        }
        assert!(it0.get("byte_size").is_none());
        assert!(it0["defaultAction"] == "slim" || it0["defaultAction"] == "keep");

        // 入队成功后源分片再变化 -> 执行原语拒绝写入（不破坏新内容）。
        let mut ar = AutoRepair::load(&data_dir);
        let ov = vec![ImageSlimOverride {
            image_id: page.items[0].image_id.clone(),
            action: ImageSlimAction::Slim,
        }];
        assert_eq!(
            ar.enqueue_image_slim_selection(&home, &tid, &page.source_fingerprint, &ov)
                .unwrap()
                .enqueued,
            1
        );
        let rep_json = serde_json::to_value(
            ar.enqueue_image_slim_selection(&home, &tid, &page.source_fingerprint, &ov)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rep_json["enqueued"], 0);
        assert!(rep_json["skipped"][0].get("threadId").is_some());

        let mut modified = fs::read_to_string(&shard).unwrap();
        modified.push('\n');
        fs::write(&shard, modified).unwrap();
        let after_change = fs::read(&shard).unwrap();
        assert_ne!(after_change, before);
        let ids: std::collections::BTreeSet<String> =
            page.items.iter().map(|i| i.image_id.clone()).collect();
        let roots = crate::codex_paths::all_sessions_dirs(&home);
        assert!(crate::repair::slim_thread_images_selected(
            &tid,
            &roots,
            &ids,
            &page.source_fingerprint
        )
        .is_err());
        assert_eq!(
            fs::read(&shard).unwrap(),
            after_change,
            "指纹不符不得改写文件"
        );
    }
}
