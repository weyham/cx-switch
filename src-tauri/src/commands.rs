//! 设置面板用的 Tauri 命令：读配置、保存并重启、查状态。

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use halcyon_core::config::{self, Config};
use halcyon_core::update::journal::UpdateJournal;

use crate::update_runtime::{UpdatePhase, UpdateStateView};
use crate::{restart_server, ShimState};

const APP_REPOSITORY: &str = "weyham/cx-switch";

/// 路由导出：弹原生保存对话框，把 JSON 写到用户选择的位置。
///
/// 返回写入的路径；用户取消对话框时返回 null。
/// 注意：不要改成前端 Blob 下载——WebView2 会静默拦截 `<a download>`，文件不会落盘。
#[tauri::command]
pub async fn export_routes_file(contents: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let Some(path) = rfd::FileDialog::new()
            .set_title("导出 Codex Switch 路由")
            .set_file_name("cx-switch-routes.json")
            .add_filter("JSON", &["json"])
            .save_file()
        else {
            return Ok(None);
        };
        std::fs::write(&path, contents).map_err(|e| format!("写入失败：{e}"))?;
        Ok(Some(path.display().to_string()))
    })
    .await
    .map_err(|e| format!("导出任务失败：{e}"))?
}
#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("只允许打开 HTTP/HTTPS 链接".into());
    }
    if url.chars().any(char::is_control) {
        return Err("链接包含非法控制字符".into());
    }

    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", &url])
        .spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(&url).spawn();
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let result = std::process::Command::new("xdg-open").arg(&url).spawn();

    result
        .map(|_| ())
        .map_err(|error| format!("打开浏览器失败：{error}"))
}

fn app_info_from_update(view: &UpdateStateView) -> Value {
    let (status, note) = match view.phase {
        UpdatePhase::Idle => ("未检查", "尚未检查GitHub Releases（公开仓）。"),
        UpdatePhase::Checking => ("检查中", "正在检查GitHub Releases（公开仓）。"),
        UpdatePhase::UpToDate => ("已是最新", "当前版本已是最新。"),
        UpdatePhase::UpdateAvailable => ("有更新", "发现已通过签名校验的可用更新。"),
        UpdatePhase::ManualDownload => ("需手动下载", "当前平台需要从 Release 页面手动下载。"),
        UpdatePhase::Downloading => ("下载中", "正在下载并校验更新。"),
        UpdatePhase::ReadyToInstall => ("待安装", "更新已下载并通过校验，等待安装。"),
        UpdatePhase::Installing => ("安装中", "更新正在安装。"),
        UpdatePhase::Completed => ("已完成", "更新已完成。"),
        UpdatePhase::Error => ("检查失败", "更新链路未完成或校验失败，已安全停止。"),
    };
    // 失败时必须能看到原因（F2）：把具体 message 拼进备注；原通用文案保留为前缀。
    let detail = if matches!(view.phase, UpdatePhase::Error) {
        view.error.as_ref().map(|error| {
            format!(
                "更新链路未完成或校验失败，已安全停止。原因：{}",
                error.message
            )
        })
    } else {
        None
    };
    json!({
        "version": view.current_version,
        "product": "Codex Switch",
        "repository": APP_REPOSITORY,
        "update_source": "GitHub Releases（公开仓，匿名读取）",
        "update_status": status,
        "update_note": detail
            .or_else(|| view.notes.clone())
            .unwrap_or_else(|| note.to_string()),
        "available_version": view.available_version,
        "release_url": view.release_url,
    })
}

/// 返回关于页需要的应用元数据。
#[tauri::command]
pub async fn get_app_info(app: AppHandle) -> Value {
    app_info_from_update(&app.state::<ShimState>().update.view().await)
}

/// 安全的更新检查占位：没有授权令牌或签名公钥时 fail closed，不访问私有 Release，也不执行下载。
#[tauri::command]
pub async fn check_update(app: AppHandle) -> Value {
    let state = app.state::<ShimState>();
    // 安装版：Velopack 更新通道（E2）。portable/非 Velopack 走自研链路。
    if state.update.install_kind().is_installed() {
        let _ = state.update.check_velopack().await;
        return app_info_from_update(&state.update.view().await);
    }
    match state.update.check().await {
        Ok(view) => app_info_from_update(&view),
        Err(error) => {
            state.update.set_error(error);
            app_info_from_update(&state.update.view().await)
        }
    }
}

#[tauri::command]
pub async fn update_download(app: AppHandle) -> Result<Value, String> {
    // 安装版：Velopack download。portable 走自研 staging。
    {
        let state = app.state::<ShimState>();
        if state.update.install_kind().is_installed() {
            return match state.update.download_velopack().await {
                Ok(()) => Ok(app_info_from_update(&state.update.view().await)),
                Err(error) => Err(error.to_string()),
            };
        }
    }
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let app_dir = exe
        .parent()
        .ok_or_else(|| "无法定位 app 目录".to_string())?;
    let staging_root = app_dir.join("updates").join("staging");
    let state = app.state::<ShimState>();
    match state.update.download(&staging_root).await {
        Ok(view) => Ok(app_info_from_update(&view)),
        Err(error) => {
            state.update.set_error(error.clone());
            Err(error.to_string())
        }
    }
}

#[cfg(target_os = "windows")]
#[tauri::command]
pub async fn update_install(app: AppHandle) -> Result<(), String> {
    let state = app.state::<ShimState>();
    // 安装版：Velopack apply + restart。portable 走自研 helper/journal。
    if state.update.install_kind().is_installed() {
        return state
            .update
            .apply_velopack()
            .await
            .map_err(|error| error.to_string());
    }
    let staged = state
        .update
        .staged()
        .ok_or_else(|| "没有已下载并验证的更新".to_string())?;
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let app_dir = exe
        .parent()
        .ok_or_else(|| "无法定位 app 目录".to_string())?
        .to_path_buf();
    let updates_dir = app_dir.join("updates");
    let rollback_dir = updates_dir.join("rollback").join(env!("CARGO_PKG_VERSION"));
    std::fs::create_dir_all(&rollback_dir).map_err(|error| error.to_string())?;
    let journal_path = updates_dir.join("halcyon-update.journal.json");
    let readiness_token = uuid::Uuid::new_v4().to_string();
    let journal = UpdateJournal::new(
        env!("CARGO_PKG_VERSION"),
        staged.version.clone(),
        &app_dir,
        &staged.staging_dir,
        &rollback_dir,
        &staged.helper_path,
        std::process::id(),
        &readiness_token,
    );
    journal
        .save(&journal_path)
        .map_err(|error| error.to_string())?;
    let launch = app_dir.join("cx-switch.exe");
    let mut helper = std::process::Command::new(&staged.helper_path);
    helper
        .arg("--protocol")
        .arg("1")
        .arg("--journal")
        .arg(&journal_path)
        .arg("--target-app")
        .arg(&app_dir)
        .arg("--launch")
        .arg(&launch)
        .arg("--expected-version")
        .arg(&staged.version)
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .arg("--readiness-token")
        .arg(&readiness_token)
        .current_dir(&app_dir);
    // updater 助手是控制台子系统进程，GUI 主进程拉起时必须抑制窗口，
    // 否则更新安装期间会弹出一个 CMD 窗口。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        helper.creation_flags(0x0800_0000);
    }
    helper.spawn().map_err(|error| error.to_string())?;
    state.update.mark_installing();
    app.exit(0);
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tauri::command]
pub async fn update_install(_app: AppHandle) -> Result<(), String> {
    Err("当前平台只支持手动下载".to_string())
}

/// 当前生效的配置（含来源说明：exe 同目录 config.json / 旧 toml 导入 / 内置默认）。
#[tauri::command]
pub fn get_config() -> Value {
    let (raw, source) = config::load_default();
    json!({ "config": raw, "source": source })
}

/// 校验并原子保存配置到平台约定位置（Windows：exe 同目录；macOS：Application Support），
/// 保留历史 `retired_entry_keys` 防止复用已退役入口 key，然后重启代理服务。
#[tauri::command]
pub fn save_config(app: AppHandle, config: Value) -> Result<Value, String> {
    let mut raw: Config =
        serde_json::from_value(config).map_err(|e| format!("配置格式错误：{e}"))?;
    let path = config::default_config_path();
    // 合并既有磁盘文件中的 retired_entry_keys，防止前端意外丢弃导致 key 复用。
    if path.exists() {
        if let Ok(existing) = config::load_json(&path) {
            for k in existing.retired_entry_keys {
                if !k.trim().is_empty() && !raw.retired_entry_keys.contains(&k) {
                    raw.retired_entry_keys.push(k);
                }
            }
        }
    }
    raw.retired_entry_keys.sort();
    raw.retired_entry_keys.dedup();
    let resolved = config::ResolvedConfig::try_from(raw.clone()).map_err(|e| e.to_string())?;
    if resolved.routes.is_empty() {
        return Err("至少需要一条上游入口".to_string());
    }
    raw.entry_order = config::normalize_entry_order(&raw.entry_order, &raw.entries);
    let parent = path
        .parent()
        .ok_or_else(|| format!("配置路径无效：{}", path.display()))?;
    std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;
    let text = serde_json::to_string_pretty(&raw).map_err(|e| e.to_string())?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        config::DEFAULT_CONFIG_NAME,
        uuid::Uuid::new_v4()
    ));
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("创建临时配置文件失败：{e}"))?;
        f.write_all(text.as_bytes())
            .and_then(|_| f.sync_all())
            .map_err(|e| format!("写入临时配置文件失败：{e}"))?;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("替换 {} 失败：{e}", path.display()));
    }
    log::info!("配置已原子保存到 {}，正在重启代理", path.display());
    restart_server(&app);
    Ok(json!({ "path": path.display().to_string() }))
}

/// 返回全部已配置入口的 API Key 脱敏状态（不含明文）。
#[tauri::command]
pub fn get_entry_api_key_statuses(app: AppHandle) -> Value {
    let state = app.state::<ShimState>();
    let statuses = state.secrets.lock().unwrap().statuses();
    json!({ "statuses": statuses })
}

/// 设置/更新某入口的受控 API Key（独立于 save_config，绝不回显明文）。
#[tauri::command]
pub fn set_entry_api_key(app: AppHandle, key: String, api_key: String) -> Result<Value, String> {
    if !config::is_valid_entry_key(key.trim()) {
        return Err(format!("入口 key 不合法：{key}"));
    }
    let state = app.state::<ShimState>();
    let status = state.secrets.lock().unwrap().set(&key, &api_key)?;
    if let Some(handle) = state.server.lock().unwrap().as_ref() {
        handle.set_entry_secret(key.trim(), Some(api_key.trim().to_string()));
    }
    if let Some(tx) = state.balance_refresh.lock().unwrap().clone() {
        let _ = tx.send(());
    }
    log::info!(
        "入口 {} 的受控 API Key 已更新（storage={}）",
        key.trim(),
        status.storage
    );
    Ok(serde_json::to_value(status).unwrap_or_else(|_| json!({ "configured": true })))
}

/// 清除某入口的受控 API Key（同步更新运行中代理内存表）。
#[tauri::command]
pub fn clear_entry_api_key(app: AppHandle, key: String) -> Result<Value, String> {
    let trimmed = key.trim();
    if !config::is_valid_entry_key(trimmed) {
        return Err(format!("入口 key 不合法：{key}"));
    }
    let state = app.state::<ShimState>();
    let status = state.secrets.lock().unwrap().clear(trimmed)?;
    if let Some(handle) = state.server.lock().unwrap().as_ref() {
        handle.set_entry_secret(trimmed, None);
    }
    log::info!("入口 {trimmed} 的受控 API Key 已清除");
    Ok(serde_json::to_value(status).unwrap_or_else(|_| json!({ "configured": false })))
}

/// 返回当前生效配置的聚合模型清单及已知限制说明（不含任何凭据）。
#[tauri::command]
pub fn get_aggregated_models() -> Result<Value, String> {
    let (raw, _) = config::load_default();
    let resolved = config::ResolvedConfig::try_from(raw).map_err(|e| e.to_string())?;
    let models = halcyon_core::codex_integration::preview_aggregated_models(&resolved);
    Ok(json!({
        "models": models,
        "multi_agent_note": halcyon_core::codex_integration::MULTI_AGENT_V2_LIMITATION_NOTE,
    }))
}

/// 生成/更新 `~/.codex/halcyon-model-catalog.json`，并按需保注释更新 `~/.codex/config.toml`。
/// 改写任何用户文件前均自动创建带时间戳备份，且绝不触碰 `auth.json`。
#[tauri::command]
pub fn sync_codex_desktop_config(
    write_config_toml: bool,
    default_model: Option<String>,
) -> Result<Value, String> {
    let codex_dir = halcyon_core::codex_paths::codex_home().ok_or("找不到用户主目录")?;
    let (raw, _) = config::load_default();
    let resolved = config::ResolvedConfig::try_from(raw).map_err(|e| e.to_string())?;
    let result = halcyon_core::codex_integration::apply_codex_desktop_config(
        &codex_dir,
        &resolved,
        default_model.as_deref(),
        write_config_toml,
    )?;
    serde_json::to_value(result).map_err(|e| e.to_string())
}

/// 异步拉取上游入口的可用模型列表（优先使用临时未保存 `api_key`，否则取受控密钥库）。
/// `api_key` 仅在内存中用于当次 GET 请求，绝不落盘、不进日志、不回显。
#[tauri::command]
pub async fn fetch_entry_models(
    app: AppHandle,
    entry_key: String,
    upstream: String,
    api_key: Option<String>,
) -> Result<Value, String> {
    let draft_key = api_key
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());
    let key = if let Some(k) = draft_key {
        k
    } else {
        let state = app.state::<ShimState>();
        let trimmed_entry = entry_key.trim();
        if trimmed_entry.is_empty() {
            return Err("请先输入或保存 API Key".to_string());
        }
        let stored = state.secrets.lock().unwrap().get_plaintext(trimmed_entry)?;
        stored
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .ok_or_else(|| "请先输入或保存 API Key".to_string())?
    };

    let result = tauri::async_runtime::spawn_blocking(move || {
        halcyon_core::model_fetch::fetch_models(&upstream, &key)
    })
    .await
    .map_err(|e| format!("拉取模型任务异常：{e}"))??;

    serde_json::to_value(result).map_err(|e| e.to_string())
}

/// 服务运行状态：是否在跑、监听地址、计数快照、配置来源。
#[tauri::command]
pub fn get_status(app: AppHandle) -> Value {
    let state = app.state::<ShimState>();
    let source = state.config_source.lock().unwrap().clone();
    let guard = state.server.lock().unwrap();
    match guard.as_ref() {
        Some(h) => json!({
            "running": true,
            "addr": h.addr().to_string(),
            "stats": h.stats().snapshot(),
            "config_source": source,
        }),
        None => json!({ "running": false, "config_source": source }),
    }
}

fn write_config_atomic(raw: &Config) -> Result<std::path::PathBuf, String> {
    let path = config::default_config_path();
    let parent = path
        .parent()
        .ok_or_else(|| format!("配置路径无效：{}", path.display()))?;
    std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?;
    let text = serde_json::to_string_pretty(raw).map_err(|e| e.to_string())?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        config::DEFAULT_CONFIG_NAME,
        uuid::Uuid::new_v4()
    ));
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("创建临时配置文件失败：{e}"))?;
        f.write_all(text.as_bytes())
            .and_then(|_| f.sync_all())
            .map_err(|e| format!("写入临时配置文件失败：{e}"))?;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("替换 {} 失败：{e}", path.display()));
    }
    Ok(path)
}

fn route_balance_json(
    route: &config::Route,
    entry: Option<&crate::RouteBalance>,
    has_key: bool,
) -> Value {
    let rows_slice = entry.map(|e| e.rows.as_slice()).unwrap_or(&[]);
    let kind = halcyon_core::balance::route_balance_kind(route, rows_slice);
    let status = entry.map(|e| e.status.clone()).unwrap_or_else(|| {
        if !has_key {
            "未配置 API Key".to_string()
        } else if halcyon_core::balance::resolve_query(route).is_none() {
            "未配置用量查询".to_string()
        } else {
            "查询中…".to_string()
        }
    });
    let rows: Vec<Value> = rows_slice
        .iter()
        .map(|q| {
            json!({
                "label": q.label,
                "pct": q.pct,
                "reset": q.reset,
                "reset_at_ms": q.reset_at_ms,
                "window_secs": q.window_secs,
                "detail": q.detail,
                "text": q.menu_text(),
            })
        })
        .collect();
    json!({
        "name": route.name,
        "display_name": route.display_name,
        "preset": route.preset,
        "kind": kind,
        "has_key": has_key,
        "status": status,
        "raw": entry.and_then(|e| e.raw.clone()),
        "fetched_at_ms": entry.and_then(|e| e.fetched_at_ms),
        "rows": rows,
    })
}

/// 各路由余额/额度查询结果（设置面板用量卡用）。
/// 返回全部已启用入口（不隐藏未配置 Key 或尚未轮询完成的入口）。
#[tauri::command]
pub fn get_balances(app: AppHandle) -> Value {
    let state = app.state::<ShimState>();
    let routes = state.routes.lock().unwrap().clone();
    let balances = state.balance_rows.lock().unwrap().clone();
    let usage_display = state.usage_display.lock().unwrap().as_str();
    let key_configured: std::collections::HashSet<String> = state
        .secrets
        .lock()
        .unwrap()
        .statuses()
        .into_iter()
        .filter(|(_, s)| s.configured)
        .map(|(k, _)| k)
        .collect();
    json!({
        "usage_display": usage_display,
        "routes": routes
            .iter()
            .filter(|r| r.enabled)
            .map(|r| route_balance_json(r, balances.get(&r.name), key_configured.contains(&r.name)))
            .collect::<Vec<_>>()
    })
}

/// 手动刷新单个入口的余额/额度（不阻塞主线程，返回最新路由余额对象）。
#[tauri::command]
pub async fn refresh_entry_balance(app: AppHandle, entry_key: String) -> Result<Value, String> {
    let key = entry_key.trim().to_string();
    let app_for_task = app.clone();
    let key_for_task = key.clone();
    let polled = tauri::async_runtime::spawn_blocking(move || {
        crate::balance_poll::poll_entry(&app_for_task, &key_for_task)
    })
    .await
    .map_err(|e| format!("刷新用量任务异常：{e}"))?;
    let Some(result) = polled else {
        return Err(format!("未找到已启用的入口：{key}"));
    };
    let state = app.state::<ShimState>();
    let route = state
        .routes
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.name == key)
        .cloned()
        .ok_or_else(|| format!("未找到已启用的入口：{key}"))?;
    let has_key = state
        .secrets
        .lock()
        .unwrap()
        .statuses()
        .into_iter()
        .any(|(k, s)| k == key && s.configured);
    Ok(route_balance_json(&route, Some(&result), has_key))
}

/// 更新全局用量展示口径（"used" / "left"），原子写入配置但不重启代理服务。
#[tauri::command]
pub fn set_usage_display(app: AppHandle, mode: String) -> Result<Value, String> {
    use tauri::Emitter;
    let parsed = config::UsageDisplay::parse(&mode)
        .ok_or_else(|| format!("无效的用量展示口径：{mode}（仅支持 used 或 left）"))?;
    let (mut raw, _) = config::load_default();
    raw.usage_display = parsed;
    write_config_atomic(&raw)?;
    let state = app.state::<ShimState>();
    *state.usage_display.lock().unwrap() = parsed;
    let _ = app.emit("usage-display-changed", json!({ "mode": parsed.as_str() }));
    Ok(json!({ "usage_display": parsed.as_str() }))
}

/// 试跑一次用量查询（设置页"用量查询"对话框的测试按钮）：
/// 不保存配置，仅使用 `SecretsStore` 中受控托管的 API Key 跑一次 取数→解析。
#[tauri::command]
pub fn test_balance_query(
    app: AppHandle,
    name: String,
    upstream: String,
    balance: Option<config::BalanceCfg>,
    preset: Option<config::Preset>,
) -> Result<Value, String> {
    let trimmed_upstream = upstream.trim_end_matches('/').to_string();
    let effective_preset =
        preset.unwrap_or_else(|| config::Preset::from_upstream(&trimmed_upstream));
    let route = config::Route {
        name: name.clone(),
        display_name: name,
        enabled: true,
        preset: effective_preset,
        upstream: trimmed_upstream,
        models: Vec::new(),
        web_search: "note".to_string(),
        web_search_note_max: 20,
        balance,
        compat: config::EffectiveCompat::default(),
    };
    let query = halcyon_core::balance::resolve_query(&route)
        .ok_or_else(|| "未识别提供商，且未配置 custom 规则（或 custom 缺 url/规则）".to_string())?;
    if let Err(e) = halcyon_core::balance::validate_custom(&query.spec) {
        return Ok(json!({ "url": query.url, "status": format!("规则不合法：{e}") }));
    }
    let state = app.state::<ShimState>();
    let auth = state
        .secrets
        .lock()
        .unwrap()
        .get_plaintext(&route.name)
        .ok()
        .flatten()
        .filter(|k| !k.trim().is_empty())
        .map(|k| format!("Bearer {k}"));
    let Some(auth) = auth else {
        return Ok(json!({ "url": query.url, "status": "请先为该入口保存 API Key" }));
    };
    match halcyon_core::balance::fetch_json(&query.url, &auth) {
        Err(e) => Ok(json!({ "url": query.url, "status": format!("查询失败：{e}") })),
        Ok(body) => {
            let raw = serde_json::to_string_pretty(&body).ok();
            match halcyon_core::balance::parse_resolved(&query, &body) {
                Ok(rows) => Ok(json!({
                    "url": query.url,
                    "status": "ok",
                    "rows": rows.iter().map(|q| json!({
                        "label": q.label,
                        "pct": q.pct,
                        "reset": q.reset,
                        "reset_at_ms": q.reset_at_ms,
                        "window_secs": q.window_secs,
                        "detail": q.detail,
                        "text": q.menu_text(),
                    })).collect::<Vec<_>>(),
                    "raw": raw,
                })),
                Err(e) => {
                    Ok(json!({ "url": query.url, "status": format!("解析失败：{e}"), "raw": raw }))
                }
            }
        }
    }
}

/// 手动触发一次余额/额度刷新。
#[tauri::command]
pub fn refresh_balances(app: AppHandle) {
    let state = app.state::<ShimState>();
    let tx = state.balance_refresh.lock().unwrap().clone();
    if let Some(tx) = tx {
        let _ = tx.send(());
    }
}

fn load_model_info_opt(
    app: &AppHandle,
    codex_dir: &std::path::Path,
) -> Option<halcyon_core::rewrite::ModelInfo> {
    let routes = app.state::<ShimState>().routes.lock().unwrap().clone();
    halcyon_core::rewrite::ModelInfo::load_with_routes(codex_dir, &routes)
}

fn load_model_info(app: &AppHandle) -> Result<halcyon_core::rewrite::ModelInfo, String> {
    let codex_dir = halcyon_core::codex_paths::codex_home().ok_or("找不到用户主目录")?;
    load_model_info_opt(app, &codex_dir).ok_or_else(|| {
        "无法读取模型配置（config.toml 缺失或未设置顶层 model）：请先在「设置」页点击「写入桌面版配置」，或在 ~/.codex/config.toml 补充默认模型后重试"
            .to_string()
    })
}

fn codex_sessions_root() -> Result<std::path::PathBuf, String> {
    let codex_dir = halcyon_core::codex_paths::codex_home().ok_or("找不到用户主目录")?;
    let root = halcyon_core::codex_paths::sessions_dir(&codex_dir);
    if !root.is_dir() {
        return Err(format!("sessions 目录不存在：{}", root.display()));
    }
    Ok(root)
}

/// 返回运行时数据目录信息（模式 / 路径 / 配置路径）。
#[tauri::command]
pub fn get_runtime_info() -> Value {
    let result = halcyon_core::data_dir::resolve(
        halcyon_core::data_dir::parse_cli_data_dir(&std::env::args().collect::<Vec<_>>())
            .as_deref(),
    );
    json!({
        "mode": if result.is_portable { "portable" } else { "installed" },
        "data_dir": result.path.to_string_lossy(),
        "config_path": result.path.join("config.json").to_string_lossy(),
    })
}

/// 修复队列：队列现状 + Codex 是否运行（决定按钮是「修复」还是「排队」）。
///
/// 异步命令：Tauri 的同步命令会在**主线程**执行，一旦阻塞会冻住整个 App
///（同步命令在主线程执行，阻塞会冻住整个 App）。所有可能阻塞的命令一律 async。
#[tauri::command]
pub async fn get_auto_repair_queue(state: tauri::State<'_, ShimState>) -> Result<Value, String> {
    // 锁内只读取（顺序：auto_repair → auto_repair_executing）；
    // 进程枚举在锁外，避免长时间占锁。
    let (queue, executing) = {
        let guard = state.auto_repair.lock().unwrap();
        let q = guard
            .as_ref()
            .and_then(|ar| serde_json::to_value(&ar.queue).ok())
            .unwrap_or(Value::Null);
        let e = *state.auto_repair_executing.lock().unwrap();
        (q, e)
    };
    // 队列文件只存身份（thread id）与修复类型；项目名/标题在入队时会被写死，
    // 之后用户改了项目归属或修了展示名解析，旧队列里永远是旧名字
    //（旧队列里固化的展示名曾显示成 cwd 兜底目录名 codex-threads-<id>）。
    // 所以读取时用展示索引实时覆盖。索引加载（SQLite + global-state）放阻塞线程池。
    let queue = tauri::async_runtime::spawn_blocking(move || {
        let mut queue = queue;
        if let Some(items) = queue
            .get_mut("items")
            .and_then(Value::as_array_mut)
            .filter(|items| !items.is_empty() && !executing)
        {
            if let Some(home) = crate::auto_repair_loop::codex_home() {
                let display =
                    halcyon_core::model_repair::load_display_index(&home.join("sessions"));
                for item in items.iter_mut() {
                    let Some(tid) = item
                        .get("threadId")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    else {
                        continue;
                    };
                    if let Some(project) = display.projects.get(&tid) {
                        item["project"] = json!(project);
                    }
                    if let Some(title) = display.titles.get(&tid) {
                        item["title"] = json!(title);
                    }
                }
            }
        }
        queue
    })
    .await
    .map_err(|e| format!("读取展示索引失败：{e}"))?;
    let codex_running = halcyon_core::auto_repair::is_codex_running(&[]);
    let recovery_required = !executing
        && crate::auto_repair_loop::codex_home()
            .is_some_and(|home| halcyon_core::migration::has_pending_migration(&home));
    Ok(json!({
        "queue": queue,
        "recovery_required": recovery_required,
        "codex_running": codex_running,
        "executing": executing,
    }))
}

/// 执行前从队列取消一个任务。
#[tauri::command]
pub async fn cancel_auto_repair_item(app: AppHandle, thread_id: String) -> Result<Value, String> {
    let state = app.state::<ShimState>();
    let cancelled = {
        let _mutation = state.auto_repair_mutation.lock().unwrap();
        let mut guard = state.auto_repair.lock().unwrap();
        if *state.auto_repair_executing.lock().unwrap() {
            return Err("正在修复，请等待本轮结束".into());
        }
        let Some(ar) = guard.as_mut() else {
            return Err("自动修复未初始化".into());
        };
        let cancelled = ar.cancel(&thread_id);
        if cancelled {
            ar.save();
        }
        cancelled
    };
    crate::auto_repair_loop::emit_queue(&app, &state);
    Ok(json!({ "cancelled": cancelled }))
}

/// 立即执行队列（Codex 运行中拒绝，由前端引导）。
#[tauri::command]
pub async fn execute_auto_repair_now(app: AppHandle) -> Result<Value, String> {
    if crate::auto_repair_loop::codex_home()
        .is_some_and(|home| halcyon_core::migration::has_pending_migration(&home))
    {
        return Err("发现未完成的迁移，请先核对相邻备份并恢复".into());
    }
    if halcyon_core::auto_repair::is_codex_running(&[]) {
        return Err("Codex 正在运行：修复将保持排队，退出 Codex 后自动执行".into());
    }
    // 执行可能持续数十秒（逐项改写 + app-server 往返）：放到阻塞线程池，
    // 既不占用主线程也不占用 tokio 工作线程。
    let handle = app.clone();
    let result =
        tauri::async_runtime::spawn_blocking(move || crate::auto_repair_loop::try_execute(&handle))
            .await
            .map_err(|e| format!("执行失败：{e}"))?;
    match result {
        Some((counts, notice)) => {
            log::info!("手动触发队列执行结束：{}（{}）", notice.title, notice.note);
            let state = app.state::<ShimState>();
            crate::auto_repair_loop::emit_queue(&app, &state);
            Ok(json!({
                "done": counts.done,
                "failed": counts.failed,
                "skipped": counts.skipped,
                "notice": notice,
            }))
        }
        None => Err("当前无可执行的修复（队列为空或正在执行中）".into()),
    }
}

/// 迁移预检只读取单个任务，不派发修复，不请求上游。
#[tauri::command]
pub async fn preview_migration(
    app: AppHandle,
    input: String,
) -> Result<halcyon_core::migration::MigrationPreview, String> {
    static PREVIEW: std::sync::Mutex<()> = std::sync::Mutex::new(());
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = PREVIEW.try_lock().map_err(|_| "已有迁移预检正在进行")?;
        let home = crate::auto_repair_loop::codex_home().ok_or("找不到用户主目录")?;
        let info = load_model_info(&app)?;
        let report = halcyon_core::migration::preview(&home, &input, &info)?;
        let latest = load_model_info(&app)?;
        if info.default_provider != latest.default_provider
            || info.default_model != latest.default_model
        {
            return Err("预检期间模型或提供商已切换，请重新检查".to_string());
        }
        Ok(report)
    })
    .await
    .map_err(|_| "迁移预检未能完成".to_string())?
}

/// 修复页统一扫描：input 为空扫全部任务，否则按深链/id 扫指定任务。
/// `include_archived` 开启时一并只读扫描 `archived_sessions`（归档任务不可自动修复）。
#[tauri::command]
pub async fn scan_unified(
    app: AppHandle,
    input: Option<String>,
    include_archived: Option<bool>,
) -> Result<Value, String> {
    // 需遍历会话目录并流式读取 `.jsonl` / `.jsonl.zst` 元数据，放到阻塞线程池避免阻塞主线程。
    let include_archived = include_archived.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        scan_unified_blocking(&app, input, include_archived)
    })
    .await
    .map_err(|e| format!("扫描失败：{e}"))?
}

fn scan_unified_blocking(
    app: &AppHandle,
    input: Option<String>,
    include_archived: bool,
) -> Result<Value, String> {
    let info = load_model_info(app)?;
    let sessions = codex_sessions_root()?;
    let home = crate::auto_repair_loop::codex_home().ok_or("找不到用户主目录")?;
    let tasks = match input.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(one) => halcyon_core::unified_scan::scan_one_with_options(
            &home,
            &sessions,
            &info,
            one,
            include_archived,
        )
        .into_iter()
        .collect::<Vec<_>>(),
        None => halcyon_core::unified_scan::scan_all_with_options(
            &home,
            &sessions,
            &info,
            include_archived,
        ),
    };
    Ok(json!({
        "default_model": info.default_model,
        "default_provider": info.default_provider,
        "tasks": tasks,
    }))
}

/// 修复页「修复所选」：仅处理独立修复项（同提供商模型、目录失效、血缘断链）。
/// 跨提供商迁移与显式模型切换统一走 `enqueue_provider_change`；
/// 离线历史图片瘦身统一走 `enqueue_image_slim`（显式专项优化）。
/// Codex 未运行时的立即执行由前端再调 execute_auto_repair_now。
#[tauri::command]
pub async fn enqueue_unified_repairs(
    app: AppHandle,
    thread_ids: Vec<String>,
) -> Result<Value, String> {
    let handle = app.clone();
    let touched =
        tauri::async_runtime::spawn_blocking(move || enqueue_unified_blocking(&handle, thread_ids))
            .await
            .map_err(|e| format!("入队失败：{e}"))??;
    let state = app.state::<ShimState>();
    crate::auto_repair_loop::emit_queue(&app, &state);
    Ok(json!({ "enqueued": touched }))
}

/// 独立专项「图片瘦身」入队命令：仅针对明文 `.jsonl` 存在超限历史图片的任务显式入队。
#[tauri::command]
pub async fn enqueue_image_slim(app: AppHandle, thread_ids: Vec<String>) -> Result<Value, String> {
    if thread_ids.is_empty() {
        return Err("请至少选择一个包含可瘦身图片的任务".to_string());
    }
    let home = crate::auto_repair_loop::codex_home()
        .ok_or_else(|| "找不到用户主目录，无法执行图片瘦身".to_string())?;
    let handle = app.clone();
    let summary = tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<ShimState>();
        let _mutation = state.auto_repair_mutation.lock().unwrap();
        let mut ar = {
            let guard = state.auto_repair.lock().unwrap();
            if *state.auto_repair_executing.lock().unwrap() {
                return Err("正在执行修复队列，请等待本轮结束".to_string());
            }
            guard
                .clone()
                .ok_or_else(|| "任务队列未初始化".to_string())?
        };
        let summary = ar.enqueue_image_slim(&home, &thread_ids)?;
        {
            let mut guard = state.auto_repair.lock().unwrap();
            if *state.auto_repair_executing.lock().unwrap() {
                return Err("正在执行修复队列，请等待本轮结束".to_string());
            }
            *guard = Some(ar);
        }
        Ok::<_, String>(summary)
    })
    .await
    .map_err(|e| format!("图片瘦身入队异常：{e}"))??;
    let state = app.state::<ShimState>();
    crate::auto_repair_loop::emit_queue(&app, &state);
    serde_json::to_value(summary).map_err(|e| e.to_string())
}

fn enqueue_unified_blocking(app: &AppHandle, thread_ids: Vec<String>) -> Result<usize, String> {
    let info = load_model_info(app)?;
    let sessions = codex_sessions_root()?;
    let home = crate::auto_repair_loop::codex_home().ok_or("找不到用户主目录")?;
    if halcyon_core::migration::has_pending_migration(&home) {
        return Err("发现未完成的迁移，请先核对相邻备份并恢复".into());
    }
    let ids = thread_ids.into_iter().collect();
    let selected = halcyon_core::unified_scan::scan_selected(&home, &sessions, &info, Some(&ids));
    let latest = load_model_info(app)?;
    if info.default_provider != latest.default_provider
        || info.default_model != latest.default_model
    {
        return Err("默认提供商或模型已变化，请重新扫描后再修复".into());
    }
    let state = app.state::<ShimState>();
    let touched = {
        let _mutation = state.auto_repair_mutation.lock().unwrap();
        let mut guard = state.auto_repair.lock().unwrap();
        if *state.auto_repair_executing.lock().unwrap() {
            return Err("正在修复，请等待本轮结束".into());
        }
        let Some(ar) = guard.as_mut() else {
            return Err("自动修复未初始化".into());
        };
        let touched = ar.enqueue_unified(&info, &selected);
        ar.save();
        touched
    };
    Ok(touched)
}

/// 修复历史（「记录」页）：JSONL 全量读取，最新在前。
#[tauri::command]
pub async fn get_repair_history() -> Value {
    tauri::async_runtime::spawn_blocking(repair_history_blocking)
        .await
        .unwrap_or_else(|_| json!({ "records": [] }))
}

fn repair_history_blocking() -> Value {
    let mut records =
        halcyon_core::auto_repair::AutoRepair::load_history(&crate::auto_repair_loop::data_dir());
    records.reverse();
    json!({ "records": records })
}

/// 删除一条修复历史（index 为「最新在前」展示顺序的下标）。
#[tauri::command]
pub async fn delete_repair_history_record(index: usize) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        halcyon_core::auto_repair::AutoRepair::delete_history_at(
            &crate::auto_repair_loop::data_dir(),
            index,
        )?;
        Ok::<Value, String>(json!({ "deleted": true }))
    })
    .await
    .map_err(|e| format!("删除历史记录失败：{e}"))?
}

/// 清空全部修复历史。
#[tauri::command]
pub async fn clear_repair_history() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let cleared = halcyon_core::auto_repair::AutoRepair::clear_history(
            &crate::auto_repair_loop::data_dir(),
        )?;
        Ok::<Value, String>(json!({ "cleared": cleared }))
    })
    .await
    .map_err(|e| format!("清空历史记录失败：{e}"))?
}

/// 读取最近一次 Codex 兼容自检报告（未检过则返回 null）。
#[tauri::command]
pub fn get_compat_report(
    state: tauri::State<'_, ShimState>,
) -> Option<halcyon_core::codex_compat_check::CompatReport> {
    state.compat_report.lock().unwrap().clone()
}

/// 立即执行一次只读 Codex 兼容自检并更新缓存报告。
#[tauri::command]
pub async fn run_compat_check_now(
    app: AppHandle,
) -> Result<halcyon_core::codex_compat_check::CompatReport, String> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::compat_check_loop::run_and_store(&handle)
            .ok_or_else(|| "找不到用户主目录，无法执行兼容自检".to_string())
    })
    .await
    .map_err(|e| format!("兼容自检执行失败：{e}"))?
}

/// 扫描 Halcyon 白名单历史备份并返回按策略预览的汇总与明细（只读）。
#[tauri::command]
pub async fn scan_repair_backups(
    policy: halcyon_core::backup_cleanup::CleanupPolicy,
) -> Result<halcyon_core::backup_cleanup::CleanupPreview, String> {
    let home = crate::auto_repair_loop::codex_home()
        .ok_or_else(|| "找不到用户主目录，无法扫描历史备份".to_string())?;
    let data_dir = crate::auto_repair_loop::data_dir();
    tauri::async_runtime::spawn_blocking(move || {
        halcyon_core::backup_cleanup::preview_cleanup_with_data_dir(&home, Some(&data_dir), policy)
    })
    .await
    .map_err(|e| format!("扫描历史备份失败：{e}"))
}

/// 按策略安全清理 Halcyon 白名单历史备份（服务端重新扫描校验，不接受前端路径）。
#[tauri::command]
pub async fn cleanup_repair_backups(
    app: AppHandle,
    policy: halcyon_core::backup_cleanup::CleanupPolicy,
) -> Result<halcyon_core::backup_cleanup::CleanupResult, String> {
    let home = crate::auto_repair_loop::codex_home()
        .ok_or_else(|| "找不到用户主目录，无法清理历史备份".to_string())?;
    let data_dir = crate::auto_repair_loop::data_dir();
    let gate = crate::auto_repair_loop::ExecutionGate::try_acquire(
        &app.state::<ShimState>().auto_repair_executing,
    )
    .ok_or_else(|| "自动修复或任务操作正在执行，请等待本轮结束后再清理备份".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _gate = gate;
        halcyon_core::backup_cleanup::cleanup_backups_with_data_dir(
            &home,
            Some(&data_dir),
            policy,
            false,
        )
    })
    .await
    .map_err(|e| format!("清理历史备份失败：{e}"))?
}

/// 列出 Codex 任务中心的任务摘要（纯只读），并下发已登记提供商清单与当前活跃提供商/模型。
#[tauri::command]
pub async fn list_codex_tasks(
    app: AppHandle,
    filter: Option<halcyon_core::task_center::TaskFilter>,
) -> Result<Value, String> {
    let home = crate::auto_repair_loop::codex_home()
        .ok_or_else(|| "找不到用户主目录，无法读取任务列表".to_string())?;
    let f = filter.unwrap_or_default();
    let (tasks, default_provider, default_model, registered_providers) =
        tauri::async_runtime::spawn_blocking(move || {
            let info = load_model_info_opt(&app, &home);
            let tasks = halcyon_core::task_center::list_tasks(&home, info.as_ref(), &f);
            let (dp, dm, reg) = halcyon_core::migration::list_registered_providers(&home);
            (tasks, dp, dm, reg)
        })
        .await
        .map_err(|e| format!("读取任务列表失败：{e}"))?;
    let codex_running = halcyon_core::auto_repair::is_codex_running(&[]);
    Ok(json!({
        "tasks": tasks,
        "codex_running": codex_running,
        "default_provider": default_provider,
        "default_model": default_model,
        "registered_providers": registered_providers,
    }))
}

/// 获取单个 Codex 任务的只读详情（分片明细、失效目录、血缘断链与回放错误）。
#[tauri::command]
pub async fn get_codex_task_detail(app: AppHandle, thread_id: String) -> Result<Value, String> {
    let home = crate::auto_repair_loop::codex_home()
        .ok_or_else(|| "找不到用户主目录，无法读取任务详情".to_string())?;
    let detail = tauri::async_runtime::spawn_blocking(move || {
        let info = load_model_info_opt(&app, &home);
        halcyon_core::task_center::get_task_detail(&home, info.as_ref(), &thread_id)
    })
    .await
    .map_err(|e| format!("读取任务详情失败：{e}"))??;
    serde_json::to_value(detail).map_err(|e| e.to_string())
}

/// 解析指定（或缺省当前活跃）提供商对应的默认目标模型与候选列表。
#[tauri::command]
pub async fn get_migration_target_options(
    app: AppHandle,
    target_provider: Option<String>,
) -> Result<Value, String> {
    let home = crate::auto_repair_loop::codex_home()
        .ok_or_else(|| "找不到用户主目录，无法解析迁移目标".to_string())?;
    let (raw, _) = config::load_default();
    let resolved = config::ResolvedConfig::try_from(raw).unwrap_or(config::ResolvedConfig {
        listen: config::DEFAULT_LISTEN.to_string(),
        log_level: "info".to_string(),
        log_file: String::new(),
        routes: Vec::new(),
        orphan_header: true,
        image_slim_threshold_mb: config::DEFAULT_IMAGE_SLIM_THRESHOLD_MB,
        image_slim_keep_recent: config::DEFAULT_IMAGE_SLIM_KEEP_RECENT,
        usage_display: config::UsageDisplay::Used,
    });
    let state = app.state::<ShimState>();
    let configured_keys: std::collections::HashSet<String> = state
        .secrets
        .lock()
        .unwrap()
        .statuses()
        .into_iter()
        .filter(|(_, s)| s.configured)
        .map(|(k, _)| k)
        .collect();
    let opts = tauri::async_runtime::spawn_blocking(move || match target_provider.as_deref() {
        Some(tp) if !tp.trim().is_empty() => {
            halcyon_core::migration::resolve_migration_target_options_for_provider(
                &home,
                tp,
                &resolved,
                &configured_keys,
            )
        }
        _ => halcyon_core::migration::resolve_migration_target_options_with_keys(
            &home,
            &resolved,
            &configured_keys,
        ),
    })
    .await
    .map_err(|e| format!("解析迁移目标失败：{e}"))?;
    serde_json::to_value(opts).map_err(|e| e.to_string())
}

/// 独立「更改提供商」入队命令：允许将所选任务切换至 Codex 已登记的任意提供商
/// （不要求等于 `config.toml` 当前全局活跃提供商），Codex 退出后串行执行。
#[tauri::command]
pub async fn enqueue_provider_change(
    app: AppHandle,
    thread_ids: Vec<String>,
    target_provider: String,
    target_model: String,
) -> Result<Value, String> {
    if thread_ids.is_empty() {
        return Err("请至少选择一个任务".to_string());
    }
    let home = crate::auto_repair_loop::codex_home()
        .ok_or_else(|| "找不到用户主目录，无法更改提供商".to_string())?;
    let handle = app.clone();
    let summary = tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<ShimState>();
        // 全程持有 auto_repair_mutation，严格按锁序读取最新队列 → 校验/合并 → 落盘 → 写回。
        let _mutation = state.auto_repair_mutation.lock().unwrap();
        let mut ar = {
            let guard = state.auto_repair.lock().unwrap();
            if *state.auto_repair_executing.lock().unwrap() {
                return Err("正在执行修复队列，请等待本轮结束".to_string());
            }
            guard
                .clone()
                .ok_or_else(|| "任务队列未初始化".to_string())?
        };
        let summary =
            ar.enqueue_provider_change(&home, &thread_ids, &target_provider, &target_model)?;
        {
            let mut guard = state.auto_repair.lock().unwrap();
            if *state.auto_repair_executing.lock().unwrap() {
                return Err("正在执行修复队列，请等待本轮结束".to_string());
            }
            *guard = Some(ar);
        }
        Ok::<_, String>(summary)
    })
    .await
    .map_err(|e| format!("更改提供商入队异常：{e}"))??;
    let mut reason_counts: std::collections::BTreeMap<&str, usize> =
        std::collections::BTreeMap::new();
    for item in &summary.skipped {
        *reason_counts.entry(item.reason.as_str()).or_insert(0) += 1;
    }
    let skipped_summary = if reason_counts.is_empty() {
        "无".to_string()
    } else {
        reason_counts
            .into_iter()
            .map(|(reason, count)| format!("{reason}={count}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    log::info!(
        "更改提供商入队完成：enqueued={} skipped={} reasons=[{}]",
        summary.enqueued,
        summary.skipped.len(),
        skipped_summary
    );
    let state = app.state::<ShimState>();
    crate::auto_repair_loop::emit_queue(&app, &state);
    serde_json::to_value(summary).map_err(|e| e.to_string())
}

/// 通过官方 `codex.exe app-server` 批量执行任务归档 / 取消归档 / 删除 / 重命名。
/// Codex 运行中或自动修复执行中一律硬拒绝；每项执行前重新探测 Codex 进程。
#[tauri::command]
pub async fn manage_codex_tasks(
    app: AppHandle,
    action: String,
    thread_ids: Vec<String>,
    new_name: Option<String>,
    backup_before_delete: Option<bool>,
) -> Result<Value, String> {
    use halcyon_core::appserver::{self, TaskBatchAction};

    if thread_ids.is_empty() {
        return Err("请至少选择一个任务".to_string());
    }
    let parsed_action = match action.trim() {
        "archive" => TaskBatchAction::Archive,
        "unarchive" => TaskBatchAction::Unarchive,
        "delete" => TaskBatchAction::Delete,
        "rename" => {
            let trimmed = new_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "重命名时请输入非空标题".to_string())?;
            TaskBatchAction::Rename(trimmed.to_string())
        }
        other => return Err(format!("不支持的任务操作：{other}")),
    };
    let home = crate::auto_repair_loop::codex_home()
        .ok_or_else(|| "找不到用户主目录，无法执行任务管理操作".to_string())?;
    if halcyon_core::migration::has_pending_migration(&home) {
        return Err("发现未完成的迁移，请先核对相邻备份并恢复".to_string());
    }
    if halcyon_core::auto_repair::is_codex_running(&[]) {
        return Err("Codex 正在运行，请先完全退出 Codex 后再执行任务管理操作".to_string());
    }
    let gate = crate::auto_repair_loop::ExecutionGate::try_acquire(
        &app.state::<ShimState>().auto_repair_executing,
    )
    .ok_or_else(|| "自动修复或任务操作正在执行，请等待本轮结束后再操作".to_string())?;
    let codex_exe = appserver::default_install_root()
        .and_then(|root| appserver::find_codex_exe(&root))
        .ok_or_else(|| "未找到本地捆绑的 codex.exe（app-server）".to_string())?;
    let data_dir = crate::auto_repair_loop::data_dir();
    let do_backup =
        matches!(parsed_action, TaskBatchAction::Delete) && backup_before_delete.unwrap_or(false);

    let outcomes = tauri::async_runtime::spawn_blocking(move || {
        let _gate = gate;
        appserver::execute_batch_actions(&codex_exe, &home, &parsed_action, &thread_ids, |tid| {
            if !do_backup {
                return Ok(None);
            }
            let shards = halcyon_core::task_center::collect_thread_shard_paths(&home, tid);
            let backup_dir =
                halcyon_core::task_center::backup_thread_shards(&data_dir, &home, tid, &shards)?;
            Ok(Some(backup_dir.display().to_string()))
        })
    })
    .await
    .map_err(|e| format!("任务批处理执行异常：{e}"))??;
    Ok(json!({ "outcomes": outcomes }))
}

/// 打开指定任务的工作目录（不存在时回退至其会话分片所在目录）。不接受前端任意路径。
#[tauri::command]
pub async fn open_task_folder(app: AppHandle, thread_id: String) -> Result<Value, String> {
    let home =
        crate::auto_repair_loop::codex_home().ok_or_else(|| "找不到用户主目录".to_string())?;
    let target_dir = tauri::async_runtime::spawn_blocking(move || {
        let info = load_model_info_opt(&app, &home);
        let detail = halcyon_core::task_center::get_task_detail(&home, info.as_ref(), &thread_id)?;
        if let Some(cwd) = detail.summary.cwd.as_deref() {
            let p = std::path::Path::new(cwd);
            if p.is_absolute() && p.is_dir() {
                return Ok::<std::path::PathBuf, String>(p.to_path_buf());
            }
        }
        let shards = halcyon_core::task_center::collect_thread_shard_paths(&home, &thread_id);
        if let Some(parent) = shards.first().and_then(|s| s.parent()) {
            return Ok(parent.to_path_buf());
        }
        Err("该任务的工作目录不存在，且未找到本地分片文件".to_string())
    })
    .await
    .map_err(|e| format!("定位任务目录失败：{e}"))??;

    #[cfg(target_os = "windows")]
    let spawn_res = std::process::Command::new("explorer.exe")
        .arg(&target_dir)
        .spawn();
    #[cfg(target_os = "macos")]
    let spawn_res = std::process::Command::new("open").arg(&target_dir).spawn();
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let spawn_res = std::process::Command::new("xdg-open")
        .arg(&target_dir)
        .spawn();
    spawn_res.map_err(|e| format!("打开目录失败：{e}"))?;
    Ok(json!({ "opened": true }))
}

/// 导出脱敏任务报告（弹原生保存对话框，仅写元数据与诊断标志）。
#[tauri::command]
pub async fn export_tasks_report(
    app: AppHandle,
    format: String,
    filter: Option<halcyon_core::task_center::TaskFilter>,
) -> Result<Option<String>, String> {
    let fmt = format.trim().to_ascii_lowercase();
    if fmt != "json" && fmt != "csv" {
        return Err(format!("不支持的导出格式：{format}（仅支持 json 或 csv）"));
    }
    let home =
        crate::auto_repair_loop::codex_home().ok_or_else(|| "找不到用户主目录".to_string())?;
    let f = filter.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let info = load_model_info_opt(&app, &home);
        let tasks = halcyon_core::task_center::list_tasks(&home, info.as_ref(), &f);
        let (default_name, filter_label, contents) = if fmt == "json" {
            (
                "cx-switch-tasks.json",
                "JSON",
                halcyon_core::task_center::export_tasks_report_json(&tasks)?,
            )
        } else {
            (
                "cx-switch-tasks.csv",
                "CSV",
                halcyon_core::task_center::export_tasks_report_csv(&tasks),
            )
        };
        let Some(path) = rfd::FileDialog::new()
            .set_title("导出脱敏任务报告")
            .set_file_name(default_name)
            .add_filter(filter_label, &[fmt.as_str()])
            .save_file()
        else {
            return Ok(None);
        };
        std::fs::write(&path, contents).map_err(|e| format!("写入报告失败：{e}"))?;
        Ok(Some(path.display().to_string()))
    })
    .await
    .map_err(|e| format!("导出任务报告失败：{e}"))?
}

/// 打开并聚焦主面板窗口（同时收起左键用量浮窗）。
#[tauri::command]
pub fn open_main_panel(app: AppHandle) {
    crate::tray::show_settings_window(&app);
}

/// 隐藏左键托盘用量浮窗。
#[tauri::command]
pub fn hide_usage_popover(app: AppHandle) {
    crate::tray::hide_usage_popover(&app);
}
