//! 任务修复队列与离线执行（模块 `auto_repair`）。
//!
//! 流程：
//! 用户在修复页手动扫描并勾选入队 →
//! Codex 完全退出后经快路径或 app-server `thread/resume` 官方路径串行执行。
//! 队列持久化，Halcyon 重启不丢；执行前用户可在面板取消；
//! 不再监听 `config.toml` 切换自动扫描入队。
//!
//! 职责拆分：队列与入队见 `queue`，离线执行引擎见 `exec`，修复历史与归属重投影见 `history`；本文件保留共享 `AutoRepair` 结构、跨域小工具与外部路径重导出。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

mod exec;
mod history;
mod queue;

#[cfg(test)]
mod tests;

pub use exec::{
    classify_codex_process_with_cmd, is_codex_running, BatchRepairEntry, BatchRepairSummary,
    CodexProcessKind, RepairCounts, RepairOutcome,
};
pub use history::RepairRecord;
pub use queue::{
    AutoRepairQueue, ProviderChangeReport, ProviderChangeSkip, QueueItem, QueueStatus, RepairKinds,
};

/// 有项目归属的 thread id 集合（仅 `.codex-global-state.sqlite`）。
pub fn project_thread_ids(codex_home: &Path) -> HashSet<String> {
    crate::global_state::load_project_thread_ids(codex_home)
}

#[derive(Clone)]
pub struct AutoRepair {
    data_dir: PathBuf,
    pub queue: AutoRepairQueue,
    halcyon_models: Option<std::collections::HashSet<String>>,
    live_halcyon_models_provider:
        Option<std::sync::Arc<dyn Fn() -> Option<std::collections::HashSet<String>> + Send + Sync>>,
}

fn warn_provider_model_mismatch(provider: &str, model: &str) {
    let safe_provider = crate::server::redact_secret_like_tokens(provider);
    let safe_model = crate::server::redact_secret_like_tokens(model);
    log::warn!(
        "默认模型与当前提供商不匹配，跳过入队与执行 provider={safe_provider} model={safe_model}"
    );
}

fn clean_path_string(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
    }
    #[cfg(not(windows))]
    {
        raw.into_owned()
    }
}
