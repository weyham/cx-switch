pub use halcyon_core::rewrite;

pub mod auto_repair_loop;
pub mod autostart;
pub mod balance_poll;
pub mod commands;
pub mod compat_check_loop;
pub mod tray;
pub mod update_check_loop;
mod update_runtime;

use std::collections::HashMap;
use std::sync::{mpsc::Sender, Arc, Mutex};

use halcyon_core::{
    auto_repair::AutoRepair,
    balance, config,
    logging::{LogHealth, TrackedRotatingWriter, LOG_MAX_SIZE},
    server::ServerHandle,
};
use tauri::{AppHandle, Emitter, Manager};

/// 自动修复的实时进度：托盘蓝点、托盘 tooltip、任务栏上方的进度卡片共用。
///
/// `total == 0` 表示"还没有可计数的总量"（扫描阶段），进度卡片显示为不确定进度。
#[derive(Debug, Clone, PartialEq)]
pub struct RepairProgress {
    pub settled: usize,
    pub total: usize,
    /// 副标题：最近一项的结果说明（含失败原因），空串表示不显示。
    pub note: String,
}

/// 自动修复的一次性提示（卡片只在"正在做"与"刚做完"两种情形出现）。
///
/// 为什么需要它：扫描完成不等于修复完成——Codex 正在运行时只能排队，
/// 此时卡片必须如实说"已排队，退出 Codex 后自动修复"，不能说"修复完成"。
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RepairNotice {
    pub title: String,
    pub note: String,
}

impl RepairNotice {
    pub fn new(title: impl Into<String>, note: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            note: note.into(),
        }
    }
}

impl RepairProgress {
    /// 扫描阶段（总量未知）。
    pub fn scanning(note: impl Into<String>) -> Self {
        Self {
            settled: 0,
            total: 0,
            note: note.into(),
        }
    }
}

/// 一条路由的余额/额度查询结果（轮询线程写入，托盘菜单与设置面板读取）。
#[derive(Debug, Clone)]
pub struct RouteBalance {
    pub rows: Vec<balance::QuotaRow>,
    /// "ok" / "未配置 API Key" / 错误文本
    pub status: String,
    /// 原始响应（pretty JSON 文本），面板"原始数据"折叠区展示用
    pub raw: Option<String>,
    /// 这次数据是什么时候取回来的（Unix 毫秒）。托盘菜单用来标注「N 分钟前」；
    /// 只有真正查成功并解析出档位时才写，失败/等待 key 都留空。
    pub fetched_at_ms: Option<i64>,
}

/// 自动更新检查的产物：有可用更新时的徽标（红点）信息。
/// 后台循环写入；托盘菜单 / tooltip 与侧边栏红点读取。
#[derive(Debug, Clone)]
pub struct UpdateBadge {
    pub version: String,
    /// 已静默下载并校验就绪（可直接安装）。
    pub ready: bool,
    /// 该平台只支持手动下载（macOS）。
    pub manual_only: bool,
}

/// 「记录」页分页单视图快照槽（仅存最新在前且已归属重投影的记录）。
pub struct RepairHistoryViewSlot {
    pub view_id: u64,
    pub records: Vec<halcyon_core::auto_repair::RepairRecord>,
}

/// 「记录」页进程内最多一份的分页视图缓存（新首屏替换旧视图；末页后释放）。
#[derive(Default)]
pub struct RepairHistoryViewCache {
    pub next_view_id: u64,
    pub current: Option<RepairHistoryViewSlot>,
}

/// `get_repair_history_page` 返回结构（camelCase 序列化）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairHistoryPage {
    pub records: Vec<halcyon_core::auto_repair::RepairRecord>,
    pub view_id: u64,
    pub next_start: Option<usize>,
    pub total: usize,
}

/// 应用全局状态。
pub struct ShimState {
    pub update: update_runtime::UpdateRuntime,
    pub server: Mutex<Option<ServerHandle>>,
    pub config_source: Mutex<String>,
    pub last_error: Mutex<String>,
    /// 当前生效的路由（供余额轮询）。
    pub routes: Mutex<Vec<config::Route>>,
    /// 受控 API Key 本地存储（与 `config.json` 分离）。
    pub secrets: Mutex<halcyon_core::secrets::SecretsStore>,
    /// 路由名 → 余额/额度结果（轮询线程写入）。
    pub balance_rows: Mutex<HashMap<String, RouteBalance>>,
    /// 每入口 UI 缓存已写入的最新轮次号（与 `balance_rows` 固定锁序：先 `balance_rounds` 后 `balance_rows`）。
    pub balance_rounds: Mutex<HashMap<String, u64>>,
    /// 共享额度快照与 Key 池运行状态（轮询写入；路由与 UI 共读此快照，不另发额度请求）。
    pub key_pool: halcyon_core::key_pool::SharedKeyPool,
    /// 任务最近使用 Key 备注名共享存储（仅 label，跨代理重启保留同一实例）。
    pub recent_key_usage: Arc<halcyon_core::recent_key_usage::RecentKeyUsageStore>,
    /// 余额手动刷新信号（托盘左键触发）。
    pub balance_refresh: Mutex<Option<Sender<()>>>,
    /// 文件日志目标健康状态，随 `/health` 暴露。
    pub log_health: Arc<LogHealth>,
    /// 队列变更串行锁（严格锁序：auto_repair_mutation → auto_repair → auto_repair_executing；
    /// `emit_queue` 永远在释放全部锁后调用）。
    pub auto_repair_mutation: Mutex<()>,
    /// 任务修复队列（持久化，手动入队，Codex 退出后后台 tick 串行执行）。
    pub auto_repair: Mutex<Option<AutoRepair>>,
    /// 队列修复与任务批处理/备份清理执行互斥旗标（通过 `ExecutionGate` RAII 持有）。
    pub auto_repair_executing: Arc<Mutex<bool>>,
    /// 队列修复进度；None = 空闲。托盘蓝点/tooltip 与进度卡片用。
    pub auto_repair_progress: Mutex<Option<RepairProgress>>,
    /// 队列修复一次性提示（完成 / 部分完成 / 暂停）；进度卡片取走后即清空。
    pub auto_repair_notice: Mutex<Option<RepairNotice>>,
    /// 自动更新检查的红点徽标；None = 没有可用更新。
    pub update_badge: Mutex<Option<UpdateBadge>>,
    /// 最近一次 Codex 兼容自检报告（纯只读、脱敏）。
    pub compat_report: Mutex<Option<halcyon_core::codex_compat_check::CompatReport>>,
    /// 全局用量展示口径（"used" / "left"）。
    pub usage_display: Mutex<config::UsageDisplay>,
    /// 「记录」页渐进展示单视图快照缓存（与旧 `get_repair_history` 全量接口并存）。
    pub repair_history_view: Mutex<RepairHistoryViewCache>,
}

impl Default for ShimState {
    fn default() -> Self {
        Self {
            update: update_runtime::UpdateRuntime::new(env!("CARGO_PKG_VERSION"))
                .expect("初始化更新运行时失败"),
            server: Mutex::new(None),
            config_source: Mutex::new(String::new()),
            last_error: Mutex::new(String::new()),
            routes: Mutex::new(Vec::new()),
            secrets: Mutex::new(halcyon_core::secrets::SecretsStore::load_default()),
            balance_rows: Mutex::new(HashMap::new()),
            balance_rounds: Mutex::new(HashMap::new()),
            key_pool: halcyon_core::key_pool::KeyPoolState::shared(),
            recent_key_usage: Arc::new(
                halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(
                    &auto_repair_loop::data_dir(),
                ),
            ),
            balance_refresh: Mutex::new(None),
            log_health: Arc::new(LogHealth::new()),
            auto_repair_mutation: Mutex::new(()),
            auto_repair: Mutex::new(None),
            auto_repair_executing: Arc::new(Mutex::new(false)),
            auto_repair_progress: Mutex::new(None),
            auto_repair_notice: Mutex::new(None),
            update_badge: Mutex::new(None),
            compat_report: Mutex::new(None),
            usage_display: Mutex::new(config::UsageDisplay::Used),
            repair_history_view: Mutex::new(RepairHistoryViewCache::default()),
        }
    }
}

/// 加载配置并启动代理服务；结果写入 ShimState（托盘红绿灯由 tray::refresh_loop 持续反映）。
pub fn start_server(app: &AppHandle) {
    start_server_inner(app);
    // 启动/重启后连接信息（监听地址 / 未运行）会变，同步刷新右键菜单。
    tray::refresh_actions_menu(app);
}

fn start_server_inner(app: &AppHandle) {
    let state = app.state::<ShimState>();
    let (raw, source) = config::load_default();
    *state.config_source.lock().unwrap() = source.clone();
    let resolved = match config::ResolvedConfig::try_from(raw) {
        Ok(r) => r,
        Err(e) => {
            *state.last_error.lock().unwrap() = "配置错误".to_string();
            log::error!("配置错误（来源：{source}）：{e}");
            return;
        }
    };
    if resolved.routes.is_empty() {
        *state.last_error.lock().unwrap() = "无路由配置".to_string();
        log::warn!("配置中没有路由（来源：{source}），代理未启动");
        return;
    }

    *state.routes.lock().unwrap() = resolved.routes.clone();
    *state.usage_display.lock().unwrap() = resolved.usage_display;
    let listen = resolved.listen.clone();
    let secrets_map = state.secrets.lock().unwrap().resolved_default_map();
    match halcyon_core::server::start_with_secrets(
        resolved,
        Some(state.log_health.clone()),
        secrets_map,
    ) {
        Ok(handle) => {
            let addr = handle.addr();
            let pool_secrets = state.secrets.lock().unwrap().resolved_pool_map();
            handle.configure_pool(state.key_pool.clone(), pool_secrets);
            handle.configure_recent_key_usage(state.recent_key_usage.clone());
            *state.server.lock().unwrap() = Some(handle);
            *state.last_error.lock().unwrap() = String::new();
            log::info!("代理已启动：http://{addr}（监听 {listen}，配置来源：{source}）");
        }
        Err(e) => {
            *state.last_error.lock().unwrap() = "监听失败（端口被占用？）".to_string();
            log::error!("监听 {listen} 失败：{e}（可能已有一个代理在运行）");
        }
    }
}

fn cleanup_completed_update() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(app_dir) = exe.parent().map(std::path::Path::to_path_buf) else {
        return;
    };
    // The helper may still be running inside staging when the new app starts.
    std::thread::spawn(move || {
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            match halcyon_core::update::install::cleanup_completed_update_once(
                &app_dir,
                env!("CARGO_PKG_VERSION"),
            ) {
                Ok(true) => return,
                Ok(false) => continue,
                Err(error) => log::warn!("更新临时文件清理等待重试：{error}"),
            }
        }
        log::warn!("已完成更新的临时文件未能在本次启动中清理，下一次启动会重试");
    });
}

fn write_readiness_if_requested(app: &AppHandle) {
    let Some(token) = std::env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .windows(2)
        .find(|pair| pair[0] == "--readiness-token")
        .map(|pair| pair[1].clone())
    else {
        return;
    };
    let initialized = app.state::<ShimState>().server.lock().unwrap().is_some();
    if !initialized {
        log::error!("更新 readiness 未写入：代理服务未成功启动");
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        log::error!("更新 readiness 未写入：无法定位当前 exe");
        return;
    };
    let Some(app_dir) = exe.parent() else {
        log::error!("更新 readiness 未写入：无法定位 app 目录");
        return;
    };
    match halcyon_core::update::install::write_readiness_after_startup(
        app_dir,
        &token,
        env!("CARGO_PKG_VERSION"),
        initialized,
        false,
        true,
    ) {
        Ok(path) => log::info!("更新 readiness 已写入：{}", path.display()),
        Err(error) => log::error!("更新 readiness 写入失败：{error}"),
    }
}

/// 便携版日志目录：exe 旁 `data\logs`（与 config.json / 队列 / 修复历史同一处）。
/// 非便携（安装版 / mac 固定目录）返回 None，由调用方回落到系统 app_log_dir。
fn portable_log_dir() -> Option<std::path::PathBuf> {
    let resolved = halcyon_core::data_dir::resolve(
        halcyon_core::data_dir::parse_cli_data_dir(&std::env::args().collect::<Vec<_>>())
            .as_deref(),
    );
    if !resolved.is_portable {
        return None;
    }
    Some(resolved.path.join("logs"))
}

/// 托盘菜单"重启代理"：停掉旧服务、重新读配置、再启动，并立刻刷新一次余额。
pub fn restart_server(app: &AppHandle) {
    let state = app.state::<ShimState>();
    if let Some(h) = state.server.lock().unwrap().take() {
        h.shutdown();
    }
    start_server(app);
    let tx = state.balance_refresh.lock().unwrap().clone();
    if let Some(tx) = tx {
        let _ = tx.send(());
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Velopack lifecycle hook: handles --veloapp-* args (install/uninstall/update etc).
    // In non-Velopack environments (portable app\, dev directory), this is a complete no-op.
    velopack::VelopackApp::build().run();

    // HALCYON_DEV=1 时跳过单实例插件：开发实例可与生产实例并存（不同端口、互不影响）
    let mut builder = tauri::Builder::default().plugin(tauri_plugin_autostart::init(
        tauri_plugin_autostart::MacosLauncher::LaunchAgent,
        None,
    ));
    builder = builder.plugin(tauri_plugin_notification::init());
    if std::env::var_os("HALCYON_DEV").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // 二次启动：聚焦已有实例的设置窗口
            tray::show_settings_window(app);
        }));
    }
    let app = builder
        .setup(|app| {
            // release 也写日志文件：开机启动这类问题只有在真实重启之后才能定位，
            // 没有日志就只剩「它没起来」这一个信息。这里不用 plugin 内建 LogDir
            // 轮转（Windows 下会带句柄删除并静默失败），改为可观测 writer。
            let log_health = Arc::new(LogHealth::new());
            // 便携版的日志必须跟随便携数据目录（exe\data\logs），不能用 app_log_dir()：
            // 后者取的是"启动者的用户环境"，从 Codex 内部（MSIX 容器）启动时会被重定向到
            // 容器视图，于是同一台机器上出现两份互不可见的 halcyon.log，
            // 排障时表现为"日志忽然停了"（2026-10-07 实际踩到）。安装版沿用系统目录。
            let log_dir = portable_log_dir().unwrap_or(app.path().app_log_dir()?);
            std::fs::create_dir_all(&log_dir)?;
            let log_writer = TrackedRotatingWriter::new(
                log_dir.join("halcyon.log"),
                log_dir.join("halcyon.log.fallback"),
                log_health.clone(),
                LOG_MAX_SIZE,
            );
            let file_dispatch = tauri_plugin_log::fern::Dispatch::new().chain(
                tauri_plugin_log::fern::Output::writer(Box::new(log_writer), "\n"),
            );
            app.handle().plugin(
                tauri_plugin_log::Builder::default()
                    .level(log::LevelFilter::Info)
                    // 默认是 UTC，日志时间会比本地早 8 小时，排障时容易看错。
                    .timezone_strategy(tauri_plugin_log::TimezoneStrategy::UseLocal)
                    .targets([
                        tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
                        tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Dispatch(
                            file_dispatch,
                        )),
                    ])
                    .build(),
            )?;
            if std::env::args().any(|arg| arg == "--autostart") {
                log::info!("本次由开机启动拉起（--autostart）");
            }
            app.manage(ShimState {
                log_health,
                ..ShimState::default()
            });
            // 必须早于 setup_tray：托盘那个「开机启动」勾选项读的就是这里的结果。
            match autostart::reconcile(app.handle()) {
                Ok(autostart::State::Enabled) => {
                    log::info!("开机启动：本份已启用，启动文件夹快捷方式已就绪")
                }
                Ok(autostart::State::HeldByOther(path)) => {
                    log::info!("开机启动：启动文件夹快捷方式由另一份安装持有（{path}），未改动")
                }
                Ok(autostart::State::Disabled) => log::info!("开机启动：未启用"),
                Err(error) => log::error!("开机启动自检失败：{error}"),
            }
            tray::setup_tray(app)?;
            tray::setup_progress_window(app.handle())?;
            tray::setup_usage_popover(app.handle())?;
            start_server(app.handle());
            write_readiness_if_requested(app.handle());
            cleanup_completed_update();
            // 余额轮询线程 + 手动刷新通道
            let tx = balance_poll::spawn(app.handle().clone());
            *app.state::<ShimState>().balance_refresh.lock().unwrap() = Some(tx);
            // 任务修复队列：加载持久化队列（自动丢弃旧版切换自动入队项）+ 启动后台执行 tick
            *app.state::<ShimState>().auto_repair.lock().unwrap() =
                Some(auto_repair_loop::load_auto_repair());
            auto_repair_loop::spawn(app.handle().clone());
            // 定时自动更新检查（启动后 60s 首次，之后每 3 小时）
            update_check_loop::spawn(app.handle().clone());
            // Codex 兼容自检（启动后 15s 首次，之后每 30 分钟按 24h 或版本变化重检）
            compat_check_loop::spawn(app.handle().clone());
            // 托盘刷新循环
            let handle = app.handle().clone();
            std::thread::spawn(move || tray::refresh_loop(handle));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_config,
            commands::save_config,
            commands::get_entry_api_key_statuses,
            commands::set_entry_api_key,
            commands::clear_entry_api_key,
            commands::delete_entry_api_key,
            commands::get_entry_key_statuses,
            commands::get_aggregated_models,
            commands::sync_codex_desktop_config,
            commands::fetch_entry_models,
            commands::get_status,
            commands::get_app_info,
            commands::open_external_url,
            commands::export_routes_file,
            commands::check_update,
            commands::update_download,
            commands::update_install,
            commands::get_balances,
            commands::refresh_balances,
            commands::refresh_entry_balance,
            commands::set_usage_display,
            commands::test_balance_query,
            commands::get_runtime_info,
            commands::get_auto_repair_queue,
            commands::cancel_auto_repair_item,
            commands::execute_auto_repair_now,
            commands::scan_unified,
            commands::preview_migration,
            commands::enqueue_unified_repairs,
            commands::enqueue_image_slim,
            commands::list_thread_images,
            commands::enqueue_image_slim_selection,
            commands::get_repair_history,
            commands::get_repair_history_page,
            commands::delete_repair_history_record,
            commands::clear_repair_history,
            commands::get_compat_report,
            commands::run_compat_check_now,
            commands::scan_repair_backups,
            commands::cleanup_repair_backups,
            commands::list_codex_tasks,
            commands::get_codex_task_detail,
            commands::get_migration_target_options,
            commands::enqueue_provider_change,
            commands::enqueue_cwd_repair,
            commands::approve_subagent_migration,
            commands::validate_subagent_migration,
            commands::pick_directory,
            commands::manage_codex_tasks,
            commands::open_task_folder,
            commands::export_tasks_report,
            commands::open_main_panel,
            commands::hide_usage_popover,
        ])
        .on_window_event(|window, event| {
            // 托盘应用惯例：关闭主窗口 = 隐藏到托盘，而不是退出
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
                // 扫描结果一次性化：通知前端清空修复页扫描状态
                let _ = window.emit("panel-hidden", ());
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");
    app.run(|app_handle, event| {
        if run_event_flushes_recent_key_usage(&event) {
            let _ = flush_recent_key_usage_for_exit(app_handle);
        }
    });
}

fn run_event_flushes_recent_key_usage(event: &tauri::RunEvent) -> bool {
    matches!(
        event,
        tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
    )
}

pub(crate) fn flush_recent_key_usage_store(
    store: &halcyon_core::recent_key_usage::RecentKeyUsageStore,
) -> bool {
    store.flush()
}

pub(crate) fn flush_recent_key_usage_for_exit(app_handle: &AppHandle) -> bool {
    let state = app_handle.state::<ShimState>();
    flush_recent_key_usage_store(state.recent_key_usage.as_ref())
}

#[cfg(test)]
mod exit_flush_tests {
    #[test]
    fn exit_run_events_and_bounded_store_flush_helper() {
        assert!(crate::run_event_flushes_recent_key_usage(
            &tauri::RunEvent::Exit
        ));
        assert!(!crate::run_event_flushes_recent_key_usage(
            &tauri::RunEvent::Ready
        ));

        let dir =
            std::env::temp_dir().join(format!("cxs-exit-flush-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = std::sync::Arc::new(
            halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(&dir),
        );
        let _background_holder = store.clone();
        let tid = "11111111-1111-4111-8111-111111111111";
        store.record(tid, "kimi", "退出回调标签", 12345);
        assert!(crate::flush_recent_key_usage_store(&store));
        let check = halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(&dir);
        assert_eq!(
            check.label_for(tid, "kimi").as_deref(),
            Some("退出回调标签")
        );
        drop(check);
        drop(store);
        drop(_background_holder);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
