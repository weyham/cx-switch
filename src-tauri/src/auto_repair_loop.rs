//! 任务修复队列的后台执行循环：
//! 仅执行用户手动入队的待执行项；Codex 完全退出后串行迁移和修复，
//! 不再监听 `config.toml` 模型/提供商切换自动扫描入队。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tauri::{AppHandle, Emitter, Manager};

use halcyon_core::appserver;
use halcyon_core::auto_repair;

use crate::ShimState;

/// RAII 执行闸门：原子检查并置位 `auto_repair_executing = true`，
/// 离开作用域（含提前 return / panic）时自动复位为 `false`。
pub struct ExecutionGate {
    flag: Arc<Mutex<bool>>,
}

impl ExecutionGate {
    pub fn try_acquire(flag: &Arc<Mutex<bool>>) -> Option<Self> {
        let mut guard = flag.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return None;
        }
        *guard = true;
        Some(Self {
            flag: Arc::clone(flag),
        })
    }
}

impl Drop for ExecutionGate {
    fn drop(&mut self) {
        let mut guard = self.flag.lock().unwrap_or_else(|e| e.into_inner());
        *guard = false;
    }
}

pub fn codex_home() -> Option<PathBuf> {
    halcyon_core::codex_paths::codex_home()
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
    let (mut worker, gate) = {
        // 与所有队列 IPC 共用约定锁序：auto_repair_mutation → auto_repair → auto_repair_executing。
        let _mutation = state.auto_repair_mutation.lock().unwrap();
        let guard = state.auto_repair.lock().unwrap();
        let ar = guard.as_ref()?;
        if ar.queue.ready_count(now_ms()) == 0 {
            return None;
        }
        let gate = ExecutionGate::try_acquire(&state.auto_repair_executing)?;
        (ar.clone(), gate)
    };
    // 注入代理当前启用路由的聚合模型集合，供非显式同提供商模型修复与扫描共用同一可用模型口径。
    {
        let routes = state.routes.lock().unwrap().clone();
        worker.set_halcyon_models(
            halcyon_core::config::enabled_aggregated_model_ids(&routes)
                .into_iter()
                .collect(),
        );
    }
    // 批次执行期间配置保存导致路由变化时，每次复核直接读取最新启用路由，而非只用批次初快照。
    let app_for_live_routes = app.clone();
    worker.set_live_halcyon_models_provider(move || {
        let st = app_for_live_routes.state::<ShimState>();
        let routes = st.routes.lock().ok()?;
        Some(
            halcyon_core::config::enabled_aggregated_model_ids(&routes)
                .into_iter()
                .collect(),
        )
    });
    {
        let total = worker.queue.ready_count(now_ms());
        *state.auto_repair_progress.lock().unwrap() = Some(crate::RepairProgress {
            settled: 0,
            total,
            note: "开始逐项修复".to_string(),
        });
    }
    let started = std::time::Instant::now();
    let original_items = worker.queue.items.clone();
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
                ar.remove_batch_item(&original_items, tid);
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
    let persist = {
        let mut guard = state.auto_repair.lock().unwrap();
        guard.as_mut().map(|ar| {
            ar.merge_batch_result(&original_items, &worker.queue);
            ar.clone()
        })
    };
    // 在释放 ExecutionGate 前落盘最终合并结果：锁外 IO、不与后续 gate 内 IPC 写入交错。
    if let Some(p) = persist {
        p.save();
    }
    drop(gate);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_gate_enforces_mutual_exclusion_and_releases_on_drop_and_panic() {
        let flag = Arc::new(Mutex::new(false));
        let g1 = ExecutionGate::try_acquire(&flag).expect("first acquire succeeds");
        assert!(*flag.lock().unwrap());
        assert!(
            ExecutionGate::try_acquire(&flag).is_none(),
            "second acquire must fail while held"
        );
        drop(g1);
        assert!(!*flag.lock().unwrap(), "normal drop must reset flag");

        let flag_clone = Arc::clone(&flag);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = ExecutionGate::try_acquire(&flag_clone).expect("acquire before panic");
            assert!(*flag_clone.lock().unwrap());
            panic!("simulated panic");
        }));
        assert!(res.is_err());
        assert!(!*flag.lock().unwrap(), "panic unwind drop must reset flag");
        assert!(ExecutionGate::try_acquire(&flag).is_some());
    }
}
