//! Codex 兼容自检后台调度：
//! 启动后延迟 15 秒首检一次；之后每 30 分钟轻量检查是否已满 24 小时
//! 或 Codex 版本号发生变化，满足任一条件即自动重检。

use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};

use halcyon_core::codex_compat_check::{self, CompatReport};

use crate::ShimState;

const INITIAL_DELAY: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_secs(30 * 60);
const RECHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// 执行一次只读兼容自检，更新共享状态并通知前端（日志仅记安全字段）。
pub fn run_and_store(app: &AppHandle) -> Option<CompatReport> {
    let home = crate::auto_repair_loop::codex_home()?;
    let report = codex_compat_check::run_check(&home, env!("CARGO_PKG_VERSION"));
    log::info!(
        "Codex 兼容自检完成：codex_version={} overall={} drift_count={}",
        report.codex_version,
        report.overall.as_str(),
        report.drift_count
    );
    let state = app.state::<ShimState>();
    *state.compat_report.lock().unwrap() = Some(report.clone());
    let _ = app.emit("compat-report-updated", &report);
    Some(report)
}

pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(INITIAL_DELAY);
        let mut last_checked: Option<Instant> = None;
        let mut last_version = String::new();
        if let Some(report) = run_and_store(&app) {
            last_checked = Some(Instant::now());
            last_version = report.codex_version;
        }
        loop {
            std::thread::sleep(POLL_INTERVAL);
            let Some(home) = crate::auto_repair_loop::codex_home() else {
                continue;
            };
            let current_version = codex_compat_check::detect_codex_version(&home);
            let due = last_checked.is_none_or(|t| t.elapsed() >= RECHECK_INTERVAL)
                || current_version != last_version;
            if due {
                if let Some(report) = run_and_store(&app) {
                    last_checked = Some(Instant::now());
                    last_version = report.codex_version;
                }
            }
        }
    });
}
