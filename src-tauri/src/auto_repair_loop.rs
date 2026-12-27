//! 任务修复队列的后台执行循环：
//! 仅执行用户手动入队的待执行项；Codex 完全退出后串行迁移和修复，
//! 不再监听 `config.toml` 模型/提供商切换自动扫描入队。

use std::path::PathBuf;

use tauri::{AppHandle, Emitter, Manager};

use halcyon_core::appserver;
use halcyon_core::auto_repair;

use crate::ShimState;

pub fn codex_home() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .map(|h| h.join(".codex"))
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn data_dir() -> PathBuf {
    halcyon_core::data_dir::resolve(
        halcyon_core::data_dir::parse_cli_data_dir(&std::env::args().collect::<Vec<_>>())
            .as_deref(),
    )
    .path
}

pub fn load_auto_repair() -> auto_repair::AutoRepair {
    auto_repair::AutoRepair::load(&data_dir())
}

/// 后台 tick：每 3 秒检查一次手动入队的待执行项，Codex 退出后自动串行执行。
pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || loop {
        tick(&app);
        std::thread::sleep(std::time::Duration::from_secs(3));
    });
}

fn tick(app: &AppHandle) {
    let Some(home) = codex_home() else {
        return;
    };
    if halcyon_core::migration::has_pending_migration(&home) {
        return;
    }
    let state = app.state::<ShimState>();
    if let Some((counts, notice)) = try_execute(app) {
        emit_queue(app, &state);
        if counts.settled() > 0 {
            use tauri_plugin_notification::NotificationExt;
            let _ = app
                .notification()
                .builder()
                .title(format!("Codex Switch {}", notice.title))
                .body(notice.note)
                .show();
        }
    }
}

/// 执行者串行独占队列；正在运行、退避期和空队列均不启动修复。
pub fn try_execute(app: &AppHandle) -> Option<(auto_repair::RepairCounts, crate::RepairNotice)> {
    let state = app.state::<ShimState>();
    {
        // 统一锁顺序：auto_repair → auto_repair_executing。
        // 反向获取会与 commands::get_auto_repair_queue 形成 AB-BA 死锁。
        let guard = state.auto_repair.lock().unwrap();
        let pending = guard
            .as_ref()
            .map(|ar| ar.queue.ready_count(now_ms()))
            .unwrap_or(0);
        if pending == 0 {
            return None;
        }
        if guard
            .as_ref()
            .is_some_and(|ar| ar.queue.retry_after_ms > now_ms())
        {
            return None;
        }
        let executing = state.auto_repair_executing.lock().unwrap();
        if *executing {
            return None;
        }
    }
    if auto_repair::is_codex_running(&[]) {
        return None;
    }
    let exe = appserver::default_install_root().and_then(|root| appserver::find_codex_exe(&root));
    let work_cwd = data_dir();
    let home = codex_home()?;
    if halcyon_core::migration::has_pending_migration(&home) {
        return None;
    }
    let mut worker = {
        let guard = state.auto_repair.lock().unwrap();
        let mut executing = state.auto_repair_executing.lock().unwrap();
        if *executing {
            return None;
        }
        let ar = guard.as_ref()?;
        if ar.queue.ready_count(now_ms()) == 0 {
            return None;
        }
        let worker = ar.clone();
        *executing = true;
        worker
    };
    {
        let total = worker.queue.ready_count(now_ms());
        *state.auto_repair_progress.lock().unwrap() = Some(crate::RepairProgress {
            settled: 0,
            total,
            note: "开始逐项修复".to_string(),
        });
    }
    let started = std::time::Instant::now();
    let summary = worker.execute_pending_summary(
        exe.as_deref(),
        &work_cwd,
        &home,
        &mut |settled, total, tid, outcome, elapsed_ms| {
            use auto_repair::RepairOutcome;
            let ok = outcome == RepairOutcome::Done;
            let skipped = outcome == RepairOutcome::Skipped;
            let short: String = tid.chars().take(8).collect();
            *state.auto_repair_progress.lock().unwrap() = Some(crate::RepairProgress {
                settled,
                total,
                note: match outcome {
                    RepairOutcome::Done => format!("{short} 已修复"),
                    RepairOutcome::Skipped => format!("{short} 已跳过，原因见修复记录"),
                    RepairOutcome::Failed => format!("{short} 失败，保留在列表中可重试"),
                },
            });
            // 仅在结算时更新面板快照，磁盘 I/O 和 app-server 往返均在锁外。
            if let Some(ar) = state.auto_repair.lock().unwrap().as_mut() {
                ar.queue.items.retain(|item| item.thread_id != tid);
            }
            let _ = app.emit(
                "auto-repair-progress",
                serde_json::json!({
                    "settled": settled,
                    "total": total,
                    "threadId": tid,
                    "ok": ok,
                    "skipped": skipped,
                    "elapsedMs": elapsed_ms,
                }),
            );
        },
    );
    let remaining = summary.remaining;
    let counts = summary.counts();
    {
        let mut guard = state.auto_repair.lock().unwrap();
        if let Some(ar) = guard.as_mut() {
            ar.queue = worker.queue;
        }
        *state.auto_repair_executing.lock().unwrap() = false;
    }
    *state.auto_repair_progress.lock().unwrap() = None;
    if !summary.items.is_empty() || summary.paused {
        let _ = app.emit("auto-repair-batch-finished", &summary);
    }
    {
        let auto_repair::RepairCounts {
            done,
            failed,
            skipped,
        } = counts;
        log::info!(
            "队列修复：成功 {done}，失败 {failed}，跳过 {skipped}，待执行 {remaining}，elapsed_ms={}",
            started.elapsed().as_millis()
        );
        let mut notice_body = format!("成功 {done} 个 · 失败 {failed} 个 · 跳过 {skipped} 个");
        let title = if halcyon_core::migration::has_pending_migration(&home) {
            notice_body.push_str("。迁移中断，请核对相邻备份后恢复");
            "修复队列已暂停"
        } else if remaining > 0 {
            notice_body.push_str(&format!(" · 仍有 {remaining} 个待执行"));
            "修复队列已暂停"
        } else if failed + skipped > 0 {
            notice_body.push_str("，详情见修复记录");
            "本轮修复已结束"
        } else {
            "队列修复完成"
        };
        let notice = crate::RepairNotice::new(title, notice_body);
        *state.auto_repair_notice.lock().unwrap() = Some(notice.clone());
        Some((counts, notice))
    }
}

pub fn emit_queue(app: &AppHandle, state: &ShimState) {
    // 锁内只做序列化，emit（IPC 分发）在锁外；调用方也不得在持锁时调用本函数。
    let payload = {
        let guard = state.auto_repair.lock().unwrap();
        guard
            .as_ref()
            .and_then(|ar| serde_json::to_value(&ar.queue).ok())
            .unwrap_or(serde_json::Value::Null)
    };
    let _ = app.emit("auto-repair-changed", payload);
}
