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

#[cfg(test)]
mod e_active_shard_recent_key_tests {
    #[test]
    fn recent_key_label_follows_unified_active_shard_entry() {
        let dir = std::env::temp_dir().join(format!("cxs-e-active-{}", uuid::Uuid::new_v4()));
        let home = dir.join("codex");
        let sessions = home.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\n\n[model_providers.halcyon]\nname = \"Halcyon\"\nbase_url = \"http://127.0.0.1:8788/v1\"\n",
        )
        .unwrap();
        let tid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let sa = sessions.join(format!("rollout-2026-01-01T00-00-00-{tid}.jsonl"));
        let sb = sessions.join(format!("rollout-2026-01-02T00-00-00-{tid}_b.jsonl"));
        for (p, m, pad) in [(&sa, "hcy-kimi/old-m", 100), (&sb, "hcy-glm/new-m", 0)] {
            let mut body = format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{tid}\",\"model_provider\":\"halcyon\"}}}}\n{{\"type\":\"event_msg\",\"timestamp\":\"2026-01-01T00:00:01Z\",\"payload\":{{\"type\":\"thread_settings_applied\",\"thread_id\":\"{tid}\",\"thread_settings\":{{\"model\":\"{m}\",\"model_provider_id\":\"halcyon\"}}}}}}\n"
            );
            for _ in 0..pad {
                body.push_str("{\"type\":\"event_msg\",\"payload\":{\"type\":\"noop\"}}\n");
            }
            std::fs::write(p, body).unwrap();
        }
        let now = std::time::SystemTime::now();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&sa)
            .unwrap()
            .set_modified(now - std::time::Duration::from_secs(300))
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&sb)
            .unwrap()
            .set_modified(now - std::time::Duration::from_secs(60))
            .unwrap();
        let info = halcyon_core::rewrite::ModelInfo::load_with_routes(&home, &[]).unwrap();
        let mut tasks = halcyon_core::task_center::list_tasks(
            &home,
            Some(&info),
            &halcyon_core::task_center::TaskFilter::default(),
        );
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].model.as_deref(), Some("hcy-glm/new-m"));
        let store =
            halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(&dir.join("data"));
        store.record(tid, "kimi", "旧 Kimi 标签", 100);
        store.record(tid, "glm", "当前 GLM 标签", 200);
        crate::commands::fill_recent_key_labels(&mut tasks, &store);
        assert_eq!(tasks[0].recent_key_label.as_deref(), Some("当前 GLM 标签"));
        let _ = std::fs::remove_dir_all(&dir);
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
    let _ = crate::flush_recent_key_usage_for_exit(&app);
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

/// 统一更新 SecretsStore 与运行中代理凭据（IPC 命令共用路径）。
/// 仅当凭据实际变化（或清除已有凭据）且存储写入成功后失效对应槽位：
/// 有 handle 走 `set_entry_key_secret`（内部代次失效），无 handle 直接对共享快照池失效槽位。
fn apply_ipc_entry_key_secret(
    secrets: &std::sync::Mutex<halcyon_core::secrets::SecretsStore>,
    server: &std::sync::Mutex<Option<halcyon_core::server::ServerHandle>>,
    key_pool: &halcyon_core::key_pool::SharedKeyPool,
    entry: &str,
    kid: &str,
    new_secret: Option<&str>,
) -> Result<halcyon_core::secrets::ApiKeyStatus, String> {
    let (status, changed) = {
        let mut s = secrets.lock().unwrap();
        match new_secret {
            Some(plain) => {
                let old = s.get_plaintext_for_key(entry, kid).ok().flatten();
                let changed = old.as_deref() != Some(plain.trim());
                (s.set_for_key(entry, kid, plain)?, changed)
            }
            None => {
                let changed = s.get_plaintext_for_key(entry, kid).ok().flatten().is_some();
                (s.clear_for_key(entry, kid)?, changed)
            }
        }
    };
    let cleaned: Option<String> = new_secret.and_then(|p| {
        let t = p.trim().to_string();
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    });
    let server_guard = server.lock().unwrap();
    if let Some(handle) = server_guard.as_ref() {
        handle.set_entry_key_secret(entry, kid, cleaned);
    } else {
        drop(server_guard);
        if changed {
            key_pool.lock().unwrap().invalidate_credential(entry, kid);
        }
    }
    Ok(status)
}
/// 设置/更新受控 API Key（独立于 save_config，绝不回显明文）。
/// 兼容旧调用 `{ key, apiKey }`（映射 default 槽位）与新契约 `{ entryKey, keyId, apiKey }`。
#[tauri::command]
pub fn set_entry_api_key(
    app: AppHandle,
    key: Option<String>,
    entry_key: Option<String>,
    key_id: Option<String>,
    api_key: String,
) -> Result<Value, String> {
    let entry = entry_key
        .as_deref()
        .or(key.as_deref())
        .unwrap_or("")
        .trim()
        .to_string();
    if !config::is_valid_entry_key(&entry) {
        return Err("入口 key 不合法".to_string());
    }
    let kid = key_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    if !config::is_valid_key_id(&kid) {
        return Err("Key id 不合法（仅支持字母、数字、-、_）".to_string());
    }
    let state = app.state::<ShimState>();
    let status = apply_ipc_entry_key_secret(
        &state.secrets,
        &state.server,
        &state.key_pool,
        &entry,
        &kid,
        Some(&api_key),
    )?;
    if let Some(tx) = state.balance_refresh.lock().unwrap().clone() {
        let _ = tx.send(());
    }
    log::info!(
        "入口 {} 的 Key {} 已更新（storage={}）",
        entry,
        kid,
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
    let status = apply_ipc_entry_key_secret(
        &state.secrets,
        &state.server,
        &state.key_pool,
        trimmed,
        "default",
        None,
    )?;
    log::info!("入口 {trimmed} 的受控 API Key 已清除");
    Ok(serde_json::to_value(status).unwrap_or_else(|_| json!({ "configured": false })))
}

/// 池化删除指定 `(entryKey, keyId)` 的 API Key（`keyId` 省略时为 `default`）。
#[tauri::command]
pub fn delete_entry_api_key(
    app: AppHandle,
    entry_key: String,
    key_id: Option<String>,
) -> Result<Value, String> {
    let entry = entry_key.trim().to_string();
    let kid = key_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    if !config::is_valid_entry_key(&entry) {
        return Err("入口 key 不合法".to_string());
    }
    if !config::is_valid_key_id(&kid) {
        return Err("Key id 不合法".to_string());
    }
    let state = app.state::<ShimState>();
    let status = apply_ipc_entry_key_secret(
        &state.secrets,
        &state.server,
        &state.key_pool,
        &entry,
        &kid,
        None,
    )?;
    if let Some(tx) = state.balance_refresh.lock().unwrap().clone() {
        let _ = tx.send(());
    }
    log::info!("入口 {entry} 的 Key {kid} 已清除");
    Ok(serde_json::to_value(status).unwrap_or_else(|_| json!({ "configured": false })))
}

/// 池化查询某入口的 Key 状态列表：返回 `[{keyId, configured, masked}]`（纯脱敏，不含明文）。
#[tauri::command]
pub fn get_entry_key_statuses(app: AppHandle, entry_key: String) -> Value {
    let entry = entry_key.trim().to_string();
    let state = app.state::<ShimState>();
    let routes = state.routes.lock().unwrap();
    let secrets = state.secrets.lock().unwrap();
    entry_key_statuses_value(&secrets, routes.iter().find(|r| r.name == entry), &entry)
}

fn entry_key_statuses_value(
    secrets: &halcyon_core::secrets::SecretsStore,
    route: Option<&config::Route>,
    entry: &str,
) -> Value {
    let mut ids: Vec<String> = vec!["default".to_string()];
    if let Some(route) = route {
        for km in &route.keys {
            if !ids.contains(&km.id) {
                ids.push(km.id.clone());
            }
        }
    }
    for kid in secrets.configured_key_ids_for_entry(entry) {
        if !ids.contains(&kid) {
            ids.push(kid);
        }
    }
    let items: Vec<Value> = ids
        .into_iter()
        .map(|kid| {
            let st = secrets.status_for_key(entry, &kid);
            json!({
                "keyId": kid,
                "configured": st.configured,
                "masked": st.mask,
            })
        })
        .collect();
    json!(items)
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
    key_pool: &halcyon_core::key_pool::SharedKeyPool,
    secrets: &halcyon_core::secrets::SecretsStore,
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
    let rows_json = |rows: &[halcyon_core::balance::QuotaRow]| -> Vec<Value> {
        rows.iter()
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
            .collect()
    };
    let rows = rows_json(rows_slice);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let keys_meta = halcyon_core::key_pool::effective_keys_for_route(route);
    let keys_items: Vec<Value> = {
        let pool = key_pool.lock().unwrap();
        let snaps = pool.route_snapshots(&route.name);
        keys_meta
            .iter()
            .map(|km| {
                let st = secrets.status_for_key(&route.name, &km.id);
                let snap = snaps.get(&km.id);
                let is_default = km.id == "default";
                let key_rows = match snap {
                    Some(s) => rows_json(&s.rows),
                    None if is_default => rows_json(rows_slice),
                    None => Vec::new(),
                };
                let key_status = match snap {
                    Some(s) => s.status.clone(),
                    None if !km.enabled => "已停用".to_string(),
                    None if is_default => status.clone(),
                    None if !st.configured => "未配置 API Key".to_string(),
                    None if halcyon_core::balance::resolve_query(route).is_none() => {
                        "未配置用量查询".to_string()
                    }
                    None => "查询中…".to_string(),
                };
                let fetched_at_ms = snap.and_then(|s| s.fetched_at_ms).or_else(|| {
                    if is_default {
                        entry.and_then(|e| e.fetched_at_ms)
                    } else {
                        None
                    }
                });
                let cooldown_until = pool.active_cooldown_until(&route.name, &km.id, now_ms);
                let windows = snap
                    .map(|s| halcyon_core::key_pool::effective_windows_json(s, now_ms))
                    .unwrap_or_default();
                json!({
                    "keyId": km.id,
                    "label": km.label,
                    "enabled": km.enabled,
                    "priority": km.priority,
                    "configured": st.configured,
                    "masked": st.mask,
                    "rows": key_rows,
                    "status": key_status,
                    "fetchedAtMs": fetched_at_ms,
                    "cooldownUntilMs": cooldown_until,
                    "windows": windows,
                })
            })
            .collect()
    };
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
        "keys": keys_items,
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
    let secrets = state.secrets.lock().unwrap();
    json!({
        "usage_display": usage_display,
        "routes": routes
            .iter()
            .filter(|r| r.enabled)
            .map(|r| {
                route_balance_json(
                    r,
                    balances.get(&r.name),
                    secrets.status_for_key(&r.name, "default").configured,
                    &state.key_pool,
                    &secrets,
                )
            })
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
    let secrets = state.secrets.lock().unwrap();
    let has_key = secrets.status_for_key(&key, "default").configured;
    Ok(route_balance_json(
        &route,
        Some(&result),
        has_key,
        &state.key_pool,
        &secrets,
    ))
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
        keys: Vec::new(),
        keys_explicit: false,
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

/// 图片瘦身预览：按页只读返回本地缩略图与默认动作（不返回原图 base64）。
#[tauri::command]
pub async fn list_thread_images(
    thread_id: String,
    cursor: Option<String>,
    page_size: Option<u32>,
) -> Result<Value, String> {
    if thread_id.trim().is_empty() {
        return Err("任务 ID 不能为空".to_string());
    }
    let home =
        crate::auto_repair_loop::codex_home().ok_or_else(|| "找不到用户主目录".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let page = halcyon_core::image_slim::list_thread_images(
            &home,
            &thread_id,
            cursor.as_deref(),
            page_size,
        )?;
        serde_json::to_value(page).map_err(|_| "序列化图片预览结果失败".to_string())
    })
    .await
    .map_err(|e| format!("图片预览任务异常：{e}"))?
}

/// 按用户在预览中的稀疏选择入队图片瘦身（后端重算默认并校验指纹/ID，fail closed 不写坏队列）。
#[tauri::command]
pub async fn enqueue_image_slim_selection(
    app: AppHandle,
    thread_id: String,
    source_fingerprint: String,
    overrides: Vec<halcyon_core::image_slim::ImageSlimOverride>,
) -> Result<Value, String> {
    if thread_id.trim().is_empty() {
        return Err("任务 ID 不能为空".to_string());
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
        let summary =
            ar.enqueue_image_slim_selection(&home, &thread_id, &source_fingerprint, &overrides)?;
        if summary.enqueued > 0 {
            let mut guard = state.auto_repair.lock().unwrap();
            if *state.auto_repair_executing.lock().unwrap() {
                return Err("正在执行修复队列，请等待本轮结束".to_string());
            }
            *guard = Some(ar);
        }
        Ok::<_, String>(summary)
    })
    .await
    .map_err(|e| format!("图片瘦身选择入队异常：{e}"))??;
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
    if let Some(home) = crate::auto_repair_loop::codex_home() {
        records = halcyon_core::auto_repair::AutoRepair::reproject_history(&home, records);
    }
    records.reverse();
    json!({ "records": records })
}

/// 「记录」页分页读取：在缓存锁内仅做取/替换/释放视图与 clone 当前页切片；快照构建由 `build` 在锁外完成。
/// `build` 返回「最新在前」的快照记录（生产闭包内含 load_history → reproject_history → reverse）。
pub(crate) fn repair_history_page_in_cache(
    cache: &std::sync::Mutex<crate::RepairHistoryViewCache>,
    view_id: Option<u64>,
    start: Option<usize>,
    limit: Option<usize>,
    build: impl FnOnce() -> Vec<halcyon_core::auto_repair::RepairRecord>,
) -> crate::RepairHistoryPage {
    let limit = limit.unwrap_or(30).clamp(1, 50);
    let need_new = view_id.is_none() || start.unwrap_or(0) == 0;

    if !need_new {
        let req_vid = view_id.unwrap_or_default();
        let offset = start.unwrap_or(0);
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        let page_slice = guard.current.as_ref().and_then(|slot| {
            if slot.view_id != req_vid {
                return None;
            }
            let total = slot.records.len();
            let start_idx = offset.min(total);
            let end_idx = start_idx.saturating_add(limit).min(total);
            let page = slot.records[start_idx..end_idx].to_vec();
            let next_start = if end_idx < total { Some(end_idx) } else { None };
            Some((page, next_start, total))
        });
        if let Some((records, next_start, total)) = page_slice {
            // 末页（或越界空页）交付后立即释放快照；后续旧 viewId 请求会安全重建。
            if next_start.is_none() {
                guard.current = None;
            }
            return crate::RepairHistoryPage {
                records,
                view_id: req_vid,
                next_start,
                total,
            };
        }
        // viewId 不存在或已被替换：guard 随本块结束释放，下面对快照的重建在锁外执行。
    }

    // 快照构建（仅 load_history + reverse，不做归属重投影）在缓存锁外执行，不持锁做文件/盘点 IO。
    let records = build();
    let total = records.len();
    let mut g = cache.lock().unwrap_or_else(|e| e.into_inner());
    g.next_view_id = g.next_view_id.saturating_add(1).max(1);
    let vid = g.next_view_id;
    let end_idx = limit.min(total);
    let page = records[..end_idx].to_vec();
    let next_start = if end_idx < total { Some(end_idx) } else { None };
    g.current = if next_start.is_some() {
        Some(crate::RepairHistoryViewSlot {
            view_id: vid,
            records,
        })
    } else {
        None
    };
    crate::RepairHistoryPage {
        records: page,
        view_id: vid,
        next_start,
        total,
    }
}

/// 删除/清空成功后释放旧分页快照，使后续旧 `viewId` 请求安全重建而不读旧快照。
pub(crate) fn invalidate_repair_history_view_in_cache(
    cache: &std::sync::Mutex<crate::RepairHistoryViewCache>,
) {
    cache.lock().unwrap_or_else(|e| e.into_inner()).current = None;
}

/// 分页快照构建：只读取历史并反转为最新在前，保留历史原 `project`/`projectSource` 字段；
/// 不做 `reproject_history` / `list_tasks_meta` 归属盘点（当前归属由前端按当前任务索引覆盖）。
pub(crate) fn build_history_page_snapshot(
    data_dir: &std::path::Path,
) -> Vec<halcyon_core::auto_repair::RepairRecord> {
    let mut records = halcyon_core::auto_repair::AutoRepair::load_history(data_dir);
    records.reverse();
    records
}

/// 修复历史分页（「记录」页渐进展示）：最新在前；viewId 缺省或 start=0 建新快照，后续页复用快照。
#[tauri::command]
pub async fn get_repair_history_page(
    app: AppHandle,
    view_id: Option<u64>,
    start: Option<usize>,
    limit: Option<usize>,
) -> crate::RepairHistoryPage {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<ShimState>();
        repair_history_page_in_cache(&state.repair_history_view, view_id, start, limit, || {
            build_history_page_snapshot(&crate::auto_repair_loop::data_dir())
        })
    })
    .await
    .unwrap_or_else(|_| crate::RepairHistoryPage {
        records: Vec::new(),
        view_id: 0,
        next_start: None,
        total: 0,
    })
}

/// 删除一条修复历史（index 为「最新在前」展示顺序的下标）。
#[tauri::command]
pub async fn delete_repair_history_record(app: AppHandle, index: usize) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        halcyon_core::auto_repair::AutoRepair::delete_history_at(
            &crate::auto_repair_loop::data_dir(),
            index,
        )?;
        let state = app.state::<ShimState>();
        invalidate_repair_history_view_in_cache(&state.repair_history_view);
        Ok::<Value, String>(json!({ "deleted": true }))
    })
    .await
    .map_err(|e| format!("删除历史记录失败：{e}"))?
}

/// 清空全部修复历史。
#[tauri::command]
pub async fn clear_repair_history(app: AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let cleared = halcyon_core::auto_repair::AutoRepair::clear_history(
            &crate::auto_repair_loop::data_dir(),
        )?;
        let state = app.state::<ShimState>();
        invalidate_repair_history_view_in_cache(&state.repair_history_view);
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

/// 从任务当前 `model_provider`/`model` 严格解析当前聚合入口（复用路由侧 `parse_aggregated_model`）。
/// 仅 `halcyon` provider 且模型为合法 `hcy-<entry_key>/<real_model>` 时返回入口 key，其余一律不猜。
fn current_aggregated_entry(task: &halcyon_core::task_center::TaskSummary) -> Option<&str> {
    if task.model_provider.as_deref() != Some(halcyon_core::config::HALCYON_PROVIDER_ID) {
        return None;
    }
    let model = task.model.as_deref()?;
    halcyon_core::config::parse_aggregated_model(model)
        .and_then(Result::ok)
        .map(|(entry_key, _)| entry_key)
}

/// 从共享使用记录按任务当前聚合入口补充 `recentKeyLabel`（list/detail 共用；当前入口未使用时不跨入口借用）。
pub(crate) fn fill_recent_key_labels(
    tasks: &mut [halcyon_core::task_center::TaskSummary],
    store: &halcyon_core::recent_key_usage::RecentKeyUsageStore,
) {
    for task in tasks.iter_mut() {
        task.recent_key_label = current_aggregated_entry(task)
            .and_then(|entry_key| store.label_for(&task.thread_id, entry_key));
    }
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
    let data_dir = crate::auto_repair_loop::data_dir();
    let recent_keys = app.state::<ShimState>().recent_key_usage.clone();
    let (tasks, default_provider, default_model, registered_providers) =
        tauri::async_runtime::spawn_blocking(move || {
            let info = load_model_info_opt(&app, &home);
            let mut tasks = halcyon_core::task_center::list_tasks_with_data_dir(
                &home,
                &data_dir,
                info.as_ref(),
                &f,
            );
            fill_recent_key_labels(&mut tasks, &recent_keys);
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
    let data_dir = crate::auto_repair_loop::data_dir();
    let recent_keys = app.state::<ShimState>().recent_key_usage.clone();
    let detail = tauri::async_runtime::spawn_blocking(move || {
        let info = load_model_info_opt(&app, &home);
        let mut detail = halcyon_core::task_center::get_task_detail_with_data_dir(
            &home,
            &data_dir,
            info.as_ref(),
            &thread_id,
        )?;
        fill_recent_key_labels(std::slice::from_mut(&mut detail.summary), &recent_keys);
        Ok::<_, String>(detail)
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
    let opts = tauri::async_runtime::spawn_blocking(move || {
        let explicit_tp = target_provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let is_openai_target = match explicit_tp.as_deref() {
            Some(tp) => tp == "openai",
            None => halcyon_core::migration::active_target_provider(&home) == "openai",
        };
        if is_openai_target {
            // 仅官方 openai 目标经隔离 CODEX_HOME 调 app-server model/list 后注入；失败/空列表由 core 回退。
            let fetched = halcyon_core::migration::fetch_openai_model_list_options(&home);
            let tp = explicit_tp.as_deref().unwrap_or("openai");
            halcyon_core::migration::resolve_migration_target_options_for_provider_with_models(
                &home,
                tp,
                &resolved,
                &configured_keys,
                fetched,
            )
        } else {
            // custom / halcyon 等其它目标完全走原解析函数，不启动 app-server、不改变原行为。
            match explicit_tp.as_deref() {
                Some(tp) => halcyon_core::migration::resolve_migration_target_options_for_provider(
                    &home,
                    tp,
                    &resolved,
                    &configured_keys,
                ),
                None => halcyon_core::migration::resolve_migration_target_options_with_keys(
                    &home,
                    &resolved,
                    &configured_keys,
                ),
            }
        }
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

/// 独立「工作目录修复」入队：仅处理工作目录确实失效的任务，不属于更改提供商流程。
#[tauri::command]
pub async fn enqueue_cwd_repair(
    app: AppHandle,
    thread_ids: Vec<String>,
    target_cwd: String,
) -> Result<Value, String> {
    if thread_ids.is_empty() {
        return Err("请至少选择一个工作目录失效的任务".to_string());
    }
    let home = crate::auto_repair_loop::codex_home()
        .ok_or_else(|| "找不到用户主目录，无法修复工作目录".to_string())?;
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
        let summary = ar.enqueue_cwd_repair(&home, &thread_ids, &target_cwd)?;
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
    .map_err(|e| format!("工作目录修复入队异常：{e}"))??;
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
    for item in &summary.skipped {
        log::info!(
            "工作目录修复入队跳过 thread_id={} reason={}",
            item.thread_id,
            item.reason
        );
    }
    log::info!(
        "工作目录修复入队完成：enqueued={} skipped={} reasons=[{}]",
        summary.enqueued,
        summary.skipped.len(),
        skipped_summary
    );
    let state = app.state::<ShimState>();
    crate::auto_repair_loop::emit_queue(&app, &state);
    serde_json::to_value(summary).map_err(|e| e.to_string())
}

/// 选择本地现有目录（供 CwdRepairDialog 使用）。取消时返回 null。
#[tauri::command]
pub async fn pick_directory() -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .pick_folder()
            .map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("目录选择任务异常：{e}"))
}

/// 在系统临时目录的独立副本上对单个子代理执行官方恢复与最小测试 turn 验收。
/// 只读源任务；验收期间与正式队列执行互斥，不修改原任务或放行队列项。
#[tauri::command]
pub async fn validate_subagent_migration(
    app: AppHandle,
    thread_id: String,
    target_provider: String,
    target_model: String,
) -> Result<Value, String> {
    if thread_id.trim().is_empty()
        || target_provider.trim().is_empty()
        || target_model.trim().is_empty()
    {
        return Err("任务 ID、目标提供商和目标模型不能为空".to_string());
    }
    let home =
        crate::auto_repair_loop::codex_home().ok_or_else(|| "找不到用户主目录".to_string())?;
    let gate = crate::auto_repair_loop::ExecutionGate::try_acquire(
        &app.state::<ShimState>().auto_repair_executing,
    )
    .ok_or_else(|| "正式修复或任务操作正在执行，请等待本轮结束后再做副本验收".to_string())?;
    let report = tauri::async_runtime::spawn_blocking(move || {
        let _gate = gate;
        halcyon_core::validation::validate_subagent_migration(
            &home,
            &thread_id,
            &target_provider,
            &target_model,
        )
    })
    .await
    .map_err(|e| format!("副本验收任务异常：{e}"))??;
    log::info!(
        "子代理副本验收完成 thread_id={} status={:?} can_approve={} original_unchanged={}",
        report.thread_id,
        report.status,
        report.can_approve,
        report.original_unchanged
    );
    serde_json::to_value(&report).map_err(|_| "序列化副本验收报告失败".to_string())
}

/// 副本验收通过后放行子代理迁移项（清除 requires_validation，其余队列语义不变）。
#[tauri::command]
pub async fn approve_subagent_migration(
    app: AppHandle,
    thread_ids: Vec<String>,
) -> Result<Value, String> {
    let handle = app.clone();
    let approved = tauri::async_runtime::spawn_blocking(move || {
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
        let approved = ar.approve_subagent_migration(&thread_ids);
        if approved > 0 {
            let mut guard = state.auto_repair.lock().unwrap();
            if *state.auto_repair_executing.lock().unwrap() {
                return Err("正在执行修复队列，请等待本轮结束".to_string());
            }
            *guard = Some(ar);
        }
        Ok::<usize, String>(approved)
    })
    .await
    .map_err(|e| format!("放行副本验收任务异常：{e}"))??;
    log::info!("子代理副本验收放行完成 approved={approved}");
    let state = app.state::<ShimState>();
    crate::auto_repair_loop::emit_queue(&app, &state);
    Ok(json!({ "approved": approved }))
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
    let is_delete = matches!(parsed_action, TaskBatchAction::Delete);
    let handle = app.clone();

    let outcomes = tauri::async_runtime::spawn_blocking(move || {
        let _gate = gate;
        // 批量删除前备份只读一次分片首行索引供全部 tid 复用，避免每个 tid 重扫全部目录（O(K×N) → O(N)）。
        // 索引无法完整建立（如超大首行分片）时直接返回 Err，在调用官方删除前 fail closed。
        let backup_index = if do_backup {
            Some(halcyon_core::task_center::index_shard_paths_by_owner(
                &home,
            )?)
        } else {
            None
        };
        let outcomes = appserver::execute_batch_actions(
            &codex_exe,
            &home,
            &parsed_action,
            &thread_ids,
            |tid| {
                if !do_backup {
                    return Ok(None);
                }
                let shards = backup_index
                    .as_ref()
                    .and_then(|m| m.get(tid).cloned())
                    .unwrap_or_default();
                let backup_dir = halcyon_core::task_center::backup_thread_shards(
                    &data_dir, &home, tid, &shards,
                )?;
                Ok(Some(backup_dir.display().to_string()))
            },
        )?;
        if is_delete {
            let state = handle.state::<ShimState>();
            // 仅记录官方返回 Done 的删除；Failed / Aborted 不写标记、保留队列待执行项。
            if let Err(e) =
                halcyon_core::task_center::record_successful_deletes(&data_dir, &outcomes)
            {
                log::warn!("任务删除标记落盘失败：{e}");
            }
            {
                // 锁顺序沿用 auto_repair_mutation → auto_repair；外层 _gate 始终持有。
                let _mutation = state.auto_repair_mutation.lock().unwrap();
                let mut guard = state.auto_repair.lock().unwrap();
                let ar = guard
                    .get_or_insert_with(|| halcyon_core::auto_repair::AutoRepair::load(&data_dir));
                let removed = ar.cancel_succeeded_deletes(&outcomes);
                if removed > 0 {
                    ar.save();
                }
            }
            // 队列锁释放后再 emit（emit_queue 自身约束不持锁调用），_gate 保护至闭包结束。
            crate::auto_repair_loop::emit_queue(&handle, &state);
        }
        Ok::<_, String>(outcomes)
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
    let data_dir = crate::auto_repair_loop::data_dir();
    let target_dir = tauri::async_runtime::spawn_blocking(move || {
        let info = load_model_info_opt(&app, &home);
        let detail = halcyon_core::task_center::get_task_detail_with_data_dir(
            &home,
            &data_dir,
            info.as_ref(),
            &thread_id,
        )?;
        if let Some(cwd) = detail.summary.cwd.as_deref() {
            let p = std::path::Path::new(cwd);
            if p.is_absolute() && p.is_dir() {
                return Ok::<std::path::PathBuf, String>(p.to_path_buf());
            }
        }
        let shards = halcyon_core::task_center::collect_thread_shard_paths(&home, &thread_id)?;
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
    let data_dir = crate::auto_repair_loop::data_dir();
    tauri::async_runtime::spawn_blocking(move || {
        let info = load_model_info_opt(&app, &home);
        let tasks = halcyon_core::task_center::list_tasks_with_data_dir(
            &home,
            &data_dir,
            info.as_ref(),
            &f,
        );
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

#[cfg(test)]
mod key_pool_ipc_tests {
    use super::*;

    struct TmpDir(std::path::PathBuf);
    impl TmpDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("cxs-keyipc-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn entry_key_statuses_returns_bare_array_with_masked_and_no_secret() {
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let s1 = "sk-legacy-secret-abcd";
        let s2 = "sk-second-secret-efgh";
        store.set("e1", s1).unwrap();
        store.set_for_key("e1", "k2", s2).unwrap();

        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            "e1".to_string(),
            config::UpstreamEntry {
                upstream: "https://api.kimi.com/coding/v1".to_string(),
                models: vec![config::EntryModel {
                    id: "m".to_string(),
                    ..Default::default()
                }],
                keys: Some(vec![
                    config::EntryKeyMeta {
                        id: "k2".to_string(),
                        label: "K2".to_string(),
                        enabled: true,
                        priority: 1,
                    },
                    config::EntryKeyMeta {
                        id: "k3".to_string(),
                        label: "K3".to_string(),
                        enabled: true,
                        priority: 2,
                    },
                ]),
                ..Default::default()
            },
        );
        let resolved = config::ResolvedConfig::try_from(config::Config {
            entries,
            ..Default::default()
        })
        .unwrap();
        let route = &resolved.routes[0];
        let val = entry_key_statuses_value(&store, Some(route), "e1");
        let arr = val.as_array().expect("必须返回裸数组而非包装对象");
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["keyId"], "default");
        assert_eq!(arr[0]["configured"], true);
        assert_eq!(arr[0]["masked"], "sk-...abcd");
        assert_eq!(arr[1]["keyId"], "k2");
        assert_eq!(arr[1]["masked"], "sk-...efgh");
        assert_eq!(arr[2]["keyId"], "k3");
        assert_eq!(arr[2]["configured"], false);
        assert!(arr[2]["masked"].is_null());
        for item in arr {
            let obj = item.as_object().unwrap();
            assert_eq!(obj.len(), 3);
            for k in ["keyId", "configured", "masked"] {
                assert!(obj.contains_key(k));
            }
        }
        let s = serde_json::to_string(&val).unwrap();
        assert!(!s.contains(s1) && !s.contains(s2));
    }

    #[test]
    fn route_balance_json_adds_camel_case_keys_without_changing_top_rows() {
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            "e".to_string(),
            config::UpstreamEntry {
                upstream: "https://api.kimi.com/coding/v1".to_string(),
                preset: Some(config::Preset::Kimi),
                models: vec![config::EntryModel {
                    id: "m".to_string(),
                    ..Default::default()
                }],
                keys: Some(vec![
                    config::EntryKeyMeta {
                        id: "default".to_string(),
                        label: "默认".to_string(),
                        enabled: true,
                        priority: 0,
                    },
                    config::EntryKeyMeta {
                        id: "k2".to_string(),
                        label: "次".to_string(),
                        enabled: true,
                        priority: 1,
                    },
                ]),
                ..Default::default()
            },
        );
        let route = config::ResolvedConfig::try_from(config::Config {
            entries,
            ..Default::default()
        })
        .unwrap()
        .routes
        .into_iter()
        .next()
        .unwrap();
        let tmp = TmpDir::new();
        let mut store = halcyon_core::secrets::SecretsStore::empty(tmp.path().join("secrets.json"));
        let secret = "sk-pool-secret-9876";
        store.set_for_key("e", "k2", secret).unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let reset = now + 3_600_000;
        let pool = halcyon_core::key_pool::KeyPoolState::shared();
        let row = halcyon_core::balance::QuotaRow {
            label: "月编程额度".to_string(),
            pct: Some(25),
            reset: Some("10-01 12:00".to_string()),
            reset_at_ms: Some(reset),
            window_secs: Some(2_592_000),
            detail: None,
        };
        {
            let mut p = pool.lock().unwrap();
            p.put_snapshot(
                "e",
                "k2",
                vec![row.clone()],
                "ok".to_string(),
                Some(now),
                halcyon_core::balance::Provider::Kimi,
                now,
            );
            p.record_quota_cooldown(
                "e",
                "k2",
                halcyon_core::key_pool::WindowKind::MonthCode,
                now,
            );
        }
        let legacy_entry = crate::RouteBalance {
            rows: vec![row],
            status: "ok".to_string(),
            raw: None,
            fetched_at_ms: Some(now),
        };
        let val = route_balance_json(&route, Some(&legacy_entry), false, &pool, &store);
        assert_eq!(val["rows"].as_array().unwrap().len(), 1);
        assert_eq!(val["rows"][0]["pct"], 25, "旧顶层 rows 完全不变");
        let keys = val["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0]["keyId"], "default");
        assert_eq!(keys[1]["keyId"], "k2");
        let k1 = &keys[1];
        for k in [
            "keyId",
            "label",
            "enabled",
            "priority",
            "configured",
            "masked",
            "rows",
            "status",
            "fetchedAtMs",
            "cooldownUntilMs",
        ] {
            assert!(k1.get(k).is_some(), "keys[] 缺少字段 {k}");
        }
        assert_eq!(k1["configured"], true);
        assert_eq!(k1["masked"], "sk-...9876");
        assert_eq!(k1["status"], "ok");
        assert_eq!(k1["cooldownUntilMs"], reset);
        assert_eq!(k1["windows"][0]["kind"], "month-code");
        assert_eq!(k1["windows"][0]["resetAtMs"], reset);
        assert_eq!(k1["windows"][0]["fetchedAtMs"], now);
        assert!(!serde_json::to_string(&val).unwrap().contains(secret));
    }

    #[test]
    fn recent_key_label_fill_attaches_for_current_entry_and_serializes_camel_case() {
        let home_dir = TmpDir::new();
        let home = home_dir.path();
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"openai\"\nmodel = \"gpt-5\"\n",
        )
        .unwrap();
        let tid_a = "11111111-1111-4111-8111-111111111111";
        let tid_b = "22222222-2222-4222-8222-222222222222";
        for (tid, name) in [(tid_a, "a"), (tid_b, "b")] {
            std::fs::write(
                home.join(format!("sessions/rollout-{name}.jsonl")),
                serde_json::json!({
                    "type": "session_meta",
                    "payload": {"id": tid, "model_provider": "openai", "cwd": "C:\\work"}
                })
                .to_string()
                    + "\n",
            )
            .unwrap();
        }
        let mut summaries = halcyon_core::task_center::list_tasks(
            home,
            None,
            &halcyon_core::task_center::TaskFilter::default(),
        );
        assert_eq!(summaries.len(), 2);
        assert!(summaries.iter().all(|s| s.recent_key_label.is_none()));
        for s in &mut summaries {
            s.model_provider = Some("halcyon".to_string());
            s.model = Some("hcy-kimi/k3.2".to_string());
        }

        let store_dir = TmpDir::new();
        let store =
            halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(store_dir.path());
        store.record(tid_a, "kimi", "Kimi 的备注", 100);
        store.record(tid_a, "glm", "GLM 的备注（跨入口更晚）", 200);
        fill_recent_key_labels(&mut summaries, &store);

        let a = summaries.iter().find(|s| s.thread_id == tid_a).unwrap();
        assert_eq!(
            a.recent_key_label.as_deref(),
            Some("Kimi 的备注"),
            "当前入口为 kimi 时必须显示 kimi 的记录，不能取跨入口更晚的 glm 记录"
        );
        assert_eq!(
            serde_json::to_value(a).unwrap()["recentKeyLabel"],
            "Kimi 的备注"
        );
        let b = summaries.iter().find(|s| s.thread_id == tid_b).unwrap();
        assert_eq!(
            b.recent_key_label, None,
            "未使用上游的任务不得伪造 recentKeyLabel"
        );
        assert!(serde_json::to_value(b)
            .unwrap()
            .get("recentKeyLabel")
            .is_none());
    }

    #[test]
    fn recent_key_label_fill_matches_current_entry_four_required_cases() {
        let store_dir = TmpDir::new();
        let store =
            halcyon_core::recent_key_usage::RecentKeyUsageStore::for_data_dir(store_dir.path());
        let tid = "11111111-1111-4111-8111-111111111111";
        store.record(tid, "kimi", "Kimi 备注", 100);
        store.record(tid, "glm", "GLM 备注", 200);

        let make_task =
            |provider: Option<&str>, model: Option<&str>| halcyon_core::task_center::TaskSummary {
                thread_id: tid.to_string(),
                title: None,
                project: None,
                project_source: None,
                parent_thread_id: None,
                cwd: None,
                cwd_exists: None,
                model_provider: provider.map(str::to_string),
                model: model.map(str::to_string),
                reasoning_effort: None,
                source: "normal".to_string(),
                archived: false,
                created_at: None,
                updated_at: None,
                rollout_path: None,
                shard_format: ".jsonl".to_string(),
                shard_count: 1,
                total_bytes: 0,
                has_complex_checkpoint: false,
                provider_mismatch: None,
                model_mismatch: None,
                provider_issue_kind: None,
                can_migrate: false,
                migrate_block_reason: None,
                stale_roots_count: 0,
                lineage_breaks_count: 0,
                oversized_images: 0,
                is_parent_of_others: false,
                recent_key_label: None,
            };
        let label_for_task = |provider: Option<&str>, model: Option<&str>| {
            let mut tasks = [make_task(provider, model)];
            fill_recent_key_labels(&mut tasks, &store);
            tasks[0].recent_key_label.clone()
        };

        // ① 历史只有 kimi 使用（另一个全新任务），当前切到 glm → None。
        let other_tid = "22222222-2222-4222-8222-222222222222";
        store.record(other_tid, "kimi", "只用过 kimi 的任务", 50);
        let mut only_kimi_task = make_task(Some("halcyon"), Some("hcy-glm/glm-4.6"));
        only_kimi_task.thread_id = other_tid.to_string();
        fill_recent_key_labels(std::slice::from_mut(&mut only_kimi_task), &store);
        assert_eq!(only_kimi_task.recent_key_label, None);

        // ② 当前 kimi → 对应 kimi label。
        assert_eq!(
            label_for_task(Some("halcyon"), Some("hcy-kimi/k3.2")).as_deref(),
            Some("Kimi 备注")
        );

        // ③ kimi / glm 各记录时，随当前模型切换各自显示（含同入口换 real_model 仍对应同一入口）。
        assert_eq!(
            label_for_task(Some("halcyon"), Some("hcy-glm/glm-4.6")).as_deref(),
            Some("GLM 备注")
        );
        assert_eq!(
            label_for_task(Some("halcyon"), Some("hcy-kimi/k3.2-flash")).as_deref(),
            Some("Kimi 备注")
        );
        assert_eq!(
            label_for_task(Some("halcyon"), Some("hcy-glm/glm-4.6-air")).as_deref(),
            Some("GLM 备注")
        );

        // ④ 非法模型 / 非 halcyon / 缺失 → None。
        for (provider, model) in [
            (Some("openai"), Some("hcy-kimi/k3.2")),
            (Some("custom"), Some("hcy-kimi/k3.2")),
            (None, Some("hcy-kimi/k3.2")),
            (Some("halcyon"), None),
            (Some("halcyon"), Some("")),
            (Some("halcyon"), Some("k3.2")),
            (Some("halcyon"), Some("hcy-kimi")),
            (Some("halcyon"), Some("hcy-kimi/")),
            (Some("halcyon"), Some("hcy-kimi/   ")),
            (Some("halcyon"), Some("hcy-bad key/m")),
        ] {
            assert_eq!(
                label_for_task(provider, model),
                None,
                "provider={provider:?} model={model:?} 不得猜测或跨入口显示 label"
            );
        }
    }
    #[test]
    fn p1k_ipc_key_changes_without_or_with_handle_invalidate_slot() {
        let tmp = TmpDir::new();
        let secrets = std::sync::Mutex::new(halcyon_core::secrets::SecretsStore::empty(
            tmp.path().join("secrets.json"),
        ));
        let key_pool = halcyon_core::key_pool::KeyPoolState::shared();
        let server: std::sync::Mutex<Option<halcyon_core::server::ServerHandle>> =
            std::sync::Mutex::new(None);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let seed_pool = |kid: &str| {
            let mut p = key_pool.lock().unwrap();
            p.put_snapshot(
                "e",
                kid,
                vec![halcyon_core::balance::QuotaRow {
                    label: "5h 额度".to_string(),
                    pct: Some(30),
                    reset: None,
                    reset_at_ms: Some(now + 3_600_000),
                    window_secs: Some(18_000),
                    detail: None,
                }],
                "ok".to_string(),
                Some(now),
                halcyon_core::balance::Provider::Glm,
                now,
            );
            p.record_quota_cooldown("e", kid, halcyon_core::key_pool::WindowKind::FiveHour, now);
        };

        apply_ipc_entry_key_secret(
            &secrets,
            &server,
            &key_pool,
            "e",
            "default",
            Some("sk-old-default-1111"),
        )
        .unwrap();
        apply_ipc_entry_key_secret(
            &secrets,
            &server,
            &key_pool,
            "e",
            "k2",
            Some("sk-old-k2-22222"),
        )
        .unwrap();
        seed_pool("default");
        seed_pool("k2");

        apply_ipc_entry_key_secret(
            &secrets,
            &server,
            &key_pool,
            "e",
            "default",
            Some("sk-new-default-3333"),
        )
        .unwrap();
        {
            let p = key_pool.lock().unwrap();
            assert!(
                p.snapshot("e", "default").is_none(),
                "无 handler 改 Key 必须失效旧快照"
            );
            assert!(
                !p.key_has_active_cooldown("e", "default", now),
                "无 handler 改 Key 必须失效旧冷却"
            );
            assert!(
                p.snapshot("e", "k2").is_some() && p.key_has_active_cooldown("e", "k2", now),
                "无 handler 改 default 不得影响其它槽位 k2"
            );
        }

        apply_ipc_entry_key_secret(&secrets, &server, &key_pool, "e", "k2", None).unwrap();
        assert!(key_pool.lock().unwrap().snapshot("e", "k2").is_none());
        apply_ipc_entry_key_secret(
            &secrets,
            &server,
            &key_pool,
            "e",
            "default",
            Some("sk-again-default-444"),
        )
        .unwrap();
        seed_pool("default");
        apply_ipc_entry_key_secret(&secrets, &server, &key_pool, "e", "default", None).unwrap();
        assert!(key_pool.lock().unwrap().snapshot("e", "default").is_none());
        assert!(!key_pool
            .lock()
            .unwrap()
            .key_has_active_cooldown("e", "default", now));

        apply_ipc_entry_key_secret(
            &secrets,
            &server,
            &key_pool,
            "e",
            "default",
            Some("sk-same-55555"),
        )
        .unwrap();
        seed_pool("default");
        let g_before = key_pool.lock().unwrap().key_generation("e", "default");
        apply_ipc_entry_key_secret(
            &secrets,
            &server,
            &key_pool,
            "e",
            "default",
            Some("sk-same-55555"),
        )
        .unwrap();
        {
            let p = key_pool.lock().unwrap();
            assert_eq!(p.key_generation("e", "default"), g_before);
            assert!(p.snapshot("e", "default").is_some());
        }

        let mut initial = std::collections::HashMap::new();
        initial.insert("e".to_string(), "sk-same-55555".to_string());
        let cfg = config::ResolvedConfig::try_from(config::Config {
            listen: "127.0.0.1:0".to_string(),
            ..Default::default()
        })
        .unwrap();
        let handle = halcyon_core::server::start_with_secrets(cfg, None, initial).unwrap();
        let mut ps = std::collections::HashMap::new();
        ps.insert(
            ("e".to_string(), "default".to_string()),
            "sk-same-55555".to_string(),
        );
        handle.configure_pool(key_pool.clone(), ps);
        let g0 = key_pool.lock().unwrap().key_generation("e", "default");
        let server2: std::sync::Mutex<Option<halcyon_core::server::ServerHandle>> =
            std::sync::Mutex::new(Some(handle));
        apply_ipc_entry_key_secret(
            &secrets,
            &server2,
            &key_pool,
            "e",
            "default",
            Some("sk-after-handle-666"),
        )
        .unwrap();
        assert_eq!(
            key_pool.lock().unwrap().key_generation("e", "default"),
            g0 + 1,
            "有 handler 时 IPC 凭据变化只递增一次代次"
        );
        assert!(key_pool.lock().unwrap().snapshot("e", "default").is_none());
        let taken = server2.lock().unwrap().take();
        if let Some(h) = taken {
            h.shutdown();
        }
    }
}
#[cfg(test)]
mod repair_history_page_tests {
    use super::*;
    use halcyon_core::auto_repair::{AutoRepair, RepairKinds, RepairRecord};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct HistTmpDir(std::path::PathBuf);
    impl HistTmpDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("cxs-histpage-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for HistTmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn rec(i: usize) -> RepairRecord {
        RepairRecord {
            thread_id: format!("synthetic-thread-{i:04}"),
            title: Some(format!("任务 {i}")),
            project: Some("原始项目".to_string()),
            project_source: Some("assignment".to_string()),
            target_cwd: None,
            kinds: RepairKinds::model_only(),
            outcome: "done".to_string(),
            details: vec!["已更新模型".to_string()],
            executed_at: format!("2026-01-01 00:{:02}:{:02}", i / 60, i % 60),
            elapsed_ms: Some(10 + i as u64),
        }
    }

    fn write_history_file(dir: &std::path::Path, items: &[RepairRecord]) {
        let mut text = String::new();
        for r in items {
            text.push_str(&serde_json::to_string(r).unwrap());
            text.push('\n');
        }
        std::fs::write(dir.join("repair-history.jsonl"), text).unwrap();
    }

    fn append_history_file(dir: &std::path::Path, items: &[RepairRecord]) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("repair-history.jsonl"))
            .unwrap();
        for r in items {
            let mut line = serde_json::to_string(r).unwrap();
            line.push('\n');
            f.write_all(line.as_bytes()).unwrap();
        }
    }

    fn make_build(
        dir: std::path::PathBuf,
        build_calls: Arc<AtomicUsize>,
    ) -> impl FnOnce() -> Vec<RepairRecord> {
        move || {
            build_calls.fetch_add(1, Ordering::SeqCst);
            build_history_page_snapshot(&dir)
        }
    }

    #[test]
    fn pages_reuse_single_snapshot_preserve_order_and_release_after_last_page() {
        let tmp = HistTmpDir::new();
        let items: Vec<RepairRecord> = (0..75).map(rec).collect();
        write_history_file(tmp.path(), &items);
        let cache = Mutex::new(crate::RepairHistoryViewCache::default());
        let build_calls = Arc::new(AtomicUsize::new(0));

        let p1 = repair_history_page_in_cache(
            &cache,
            None,
            None,
            None,
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_eq!(p1.total, 75);
        assert_eq!(p1.records.len(), 30, "默认 limit 为 30");
        assert_eq!(p1.next_start, Some(30));
        assert!(p1.view_id >= 1);
        assert_eq!(p1.records[0].thread_id, "synthetic-thread-0074");
        assert_eq!(
            p1.records[0].project.as_deref(),
            Some("原始项目"),
            "分页保留历史原 project 字段"
        );

        let vid = p1.view_id;
        let p2 = repair_history_page_in_cache(
            &cache,
            Some(vid),
            p1.next_start,
            None,
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_eq!(p2.view_id, vid, "后续页复用同一 viewId");
        assert_eq!(p2.records.len(), 30);
        assert_eq!(p2.records[0].project_source.as_deref(), Some("assignment"));
        assert_eq!(p2.next_start, Some(60));
        assert_eq!(
            build_calls.load(Ordering::SeqCst),
            1,
            "翻页不再 load_history"
        );

        let p3 = repair_history_page_in_cache(
            &cache,
            Some(vid),
            p2.next_start,
            Some(30),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_eq!(p3.view_id, vid);
        assert_eq!(p3.records.len(), 15);
        assert_eq!(p3.total, 75);
        assert_eq!(p3.next_start, None, "末页 nextStart 为 null");
        assert!(
            cache.lock().unwrap().current.is_none(),
            "末页交付后释放快照缓存"
        );
        assert_eq!(build_calls.load(Ordering::SeqCst), 1);

        let mut joined: Vec<String> = Vec::new();
        for p in [&p1, &p2, &p3] {
            for r in &p.records {
                joined.push(r.thread_id.clone());
            }
        }
        let mut expected: Vec<String> = items.iter().map(|r| r.thread_id.clone()).collect();
        expected.reverse();
        assert_eq!(joined, expected, "拼接分页必须等于原最新在前全量顺序");

        let after_release = repair_history_page_in_cache(
            &cache,
            Some(vid),
            Some(75),
            Some(30),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_ne!(after_release.view_id, vid);
        assert_eq!(after_release.records[0].thread_id, "synthetic-thread-0074");
    }

    #[test]
    fn limit_clamped_and_exact_next_start_boundaries() {
        let tmp = HistTmpDir::new();
        write_history_file(tmp.path(), &(0..130).map(rec).collect::<Vec<_>>());
        let cache = Mutex::new(crate::RepairHistoryViewCache::default());
        let mk = || {
            let dir = tmp.path().to_path_buf();
            move || {
                let mut r = AutoRepair::load_history(&dir);
                r.reverse();
                r
            }
        };
        let p1 = repair_history_page_in_cache(&cache, None, None, Some(100), mk());
        assert_eq!(p1.records.len(), 50, "limit 上限 50");
        assert_eq!(p1.next_start, Some(50));
        let vid = p1.view_id;
        let p2 = repair_history_page_in_cache(&cache, Some(vid), Some(50), Some(100), mk());
        assert_eq!(p2.records.len(), 50);
        assert_eq!(p2.next_start, Some(100));
        let p3 = repair_history_page_in_cache(&cache, Some(vid), p2.next_start, Some(100), mk());
        assert_eq!(p3.records.len(), 30);
        assert_eq!(p3.next_start, None);

        let p_zero = repair_history_page_in_cache(&cache, None, Some(0), Some(0), mk());
        assert_eq!(p_zero.records.len(), 1, "limit=0 收敛到 >=1 防死循环");
        assert_eq!(p_zero.next_start, Some(1));

        let tmp50 = HistTmpDir::new();
        write_history_file(tmp50.path(), &(0..50).map(rec).collect::<Vec<_>>());
        let cache50 = Mutex::new(crate::RepairHistoryViewCache::default());
        let exact = repair_history_page_in_cache(&cache50, None, Some(0), Some(50), {
            let d = tmp50.path().to_path_buf();
            move || {
                let mut r = AutoRepair::load_history(&d);
                r.reverse();
                r
            }
        });
        assert_eq!(
            exact.next_start, None,
            "首页即整页满且到末尾时 nextStart 直接 null"
        );
        assert!(cache50.lock().unwrap().current.is_none());

        let tmp0 = HistTmpDir::new();
        write_history_file(tmp0.path(), &[]);
        let cache0 = Mutex::new(crate::RepairHistoryViewCache::default());
        let empty = repair_history_page_in_cache(&cache0, None, None, None, {
            let d = tmp0.path().to_path_buf();
            move || AutoRepair::load_history(&d)
        });
        assert_eq!(empty.total, 0);
        assert!(empty.records.is_empty());
        assert_eq!(empty.next_start, None);
    }
    #[test]
    fn new_home_or_start_zero_rebuilds_snapshot_isolated_and_bounded_single_view() {
        let tmp = HistTmpDir::new();
        write_history_file(tmp.path(), &(0..40).map(rec).collect::<Vec<_>>());
        let cache = Mutex::new(crate::RepairHistoryViewCache::default());
        let build_calls = Arc::new(AtomicUsize::new(0));

        let pa = repair_history_page_in_cache(
            &cache,
            None,
            None,
            Some(10),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        let vid_a = pa.view_id;
        assert_eq!(pa.total, 40);

        // 快照建立后磁盘新增记录：旧 view 后续页仍来自同一快照（total 不变、不重新 build）。
        append_history_file(
            tmp.path(),
            &[rec(100), rec(101), rec(102), rec(103), rec(104)],
        );
        let pa_next = repair_history_page_in_cache(
            &cache,
            Some(vid_a),
            Some(10),
            Some(10),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_eq!(pa_next.view_id, vid_a);
        assert_eq!(
            pa_next.total, 40,
            "旧 view 快照隔离：新落盘记录不混入在途快照"
        );
        assert_eq!(pa_next.records[0].thread_id, "synthetic-thread-0029");
        assert_eq!(
            build_calls.load(Ordering::SeqCst),
            1,
            "后续页不重算归属/不重读历史"
        );

        // 即使带 viewId，只要 start=0 也必须创建新快照。
        let p_re = repair_history_page_in_cache(
            &cache,
            Some(vid_a),
            Some(0),
            Some(10),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert!(p_re.view_id > vid_a, "start=0 新快照 viewId 单调递增");
        assert_eq!(p_re.total, 45);
        assert_eq!(p_re.records[0].thread_id, "synthetic-thread-0104");
        assert_eq!(build_calls.load(Ordering::SeqCst), 2);
        {
            let g = cache.lock().unwrap();
            let slot = g.current.as_ref().unwrap();
            assert_eq!(slot.view_id, p_re.view_id, "单视图容器只保留最新一个 view");
            assert_eq!(slot.records.len(), 45);
        }

        // 连续多次新首屏：viewId 严格单调、始终只有一份视图（有界不增长）。
        let mut last_vid = p_re.view_id;
        for _ in 0..6 {
            let pn = repair_history_page_in_cache(
                &cache,
                None,
                Some(0),
                Some(10),
                make_build(tmp.path().to_path_buf(), build_calls.clone()),
            );
            assert!(pn.view_id > last_vid);
            last_vid = pn.view_id;
            assert_eq!(
                cache.lock().unwrap().current.as_ref().unwrap().view_id,
                last_vid
            );
        }
    }

    #[test]
    fn view_id_mismatch_safely_rebuilds_and_contract_has_no_paths() {
        let tmp = HistTmpDir::new();
        write_history_file(tmp.path(), &(0..45).map(rec).collect::<Vec<_>>());
        let cache = Mutex::new(crate::RepairHistoryViewCache::default());
        let build_calls = Arc::new(AtomicUsize::new(0));

        let p1 = repair_history_page_in_cache(
            &cache,
            None,
            None,
            Some(10),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        // viewId 匹配且 start>0 时复用原快照后续页（不重新 build、viewId 不变）。
        let p1_again = repair_history_page_in_cache(
            &cache,
            Some(p1.view_id),
            Some(10),
            Some(10),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_eq!(p1_again.view_id, p1.view_id);
        assert_eq!(p1_again.records[0].thread_id, "synthetic-thread-0034");
        assert_eq!(
            build_calls.load(Ordering::SeqCst),
            1,
            "viewId 匹配时不重新构建快照"
        );

        // 不存在的 viewId：安全新建新快照并返回新快照的第 0 偏移首页。
        let unknown = repair_history_page_in_cache(
            &cache,
            Some(999_999),
            Some(20),
            Some(10),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_ne!(unknown.view_id, 999_999);
        assert!(unknown.view_id > p1.view_id);
        assert_eq!(unknown.total, 45);
        assert_eq!(unknown.records.len(), 10);
        assert_eq!(unknown.records[0].thread_id, "synthetic-thread-0044");
        assert_eq!(unknown.next_start, Some(10));
        assert_eq!(build_calls.load(Ordering::SeqCst), 2);

        // 已被替换的旧 viewId：同样安全新建，不报错、不混旧数据，且序列化无本机路径。
        let stale_old = repair_history_page_in_cache(
            &cache,
            Some(p1.view_id),
            Some(30),
            Some(10),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_ne!(stale_old.view_id, p1.view_id);
        assert_eq!(stale_old.records[0].thread_id, "synthetic-thread-0044");
        let val = serde_json::to_value(&stale_old).unwrap();
        let mut keys: Vec<&str> = val
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(keys, vec!["nextStart", "records", "total", "viewId"]);
        assert_eq!(val["viewId"].as_u64(), Some(stale_old.view_id));
        assert_eq!(val["total"].as_u64(), Some(45));
        let s = serde_json::to_string(&val).unwrap();
        assert!(!s.contains(&tmp.path().to_string_lossy().to_string()));
        assert!(cache.lock().unwrap().current.is_some());
    }

    #[test]
    fn display_index_alignment_and_delete_or_clear_invalidation_rebuilds() {
        let tmp = HistTmpDir::new();
        let items: Vec<RepairRecord> = (0..40).map(rec).collect();
        write_history_file(tmp.path(), &items);
        let original_bytes = std::fs::read(tmp.path().join("repair-history.jsonl")).unwrap();

        let cache = Mutex::new(crate::RepairHistoryViewCache::default());
        let build_calls = Arc::new(AtomicUsize::new(0));

        let p1 = repair_history_page_in_cache(
            &cache,
            None,
            None,
            Some(7),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        let p2 = repair_history_page_in_cache(
            &cache,
            Some(p1.view_id),
            p1.next_start,
            Some(7),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_eq!(p2.view_id, p1.view_id, "删除前分页复用同一 viewId");

        // 跨页拼接下标与 delete_history_at 的 displayIndex（最新在前）完全对齐。
        let mut joined: Vec<&RepairRecord> = Vec::new();
        for r in p1.records.iter().chain(p2.records.iter()) {
            joined.push(r);
        }
        let g = 7 + 3; // p2 第 4 条对应全局 displayIndex = 10
        let target_tid = joined[g].thread_id.clone();
        let tmp_copy = HistTmpDir::new();
        std::fs::copy(
            tmp.path().join("repair-history.jsonl"),
            tmp_copy.path().join("repair-history.jsonl"),
        )
        .unwrap();
        AutoRepair::delete_history_at(tmp_copy.path(), g).unwrap();
        let mut after_del = AutoRepair::load_history(tmp_copy.path());
        after_del.reverse();
        assert!(
            !after_del.iter().any(|r| r.thread_id == target_tid),
            "displayIndex 删除的正是分页中该下标记录"
        );
        assert_eq!(after_del.len(), items.len() - 1);

        // 原文件在分页/重投影过程中未被改写。
        assert_eq!(
            std::fs::read(tmp.path().join("repair-history.jsonl")).unwrap(),
            original_bytes
        );

        // 删除成功后失效旧 view：旧 viewId 请求安全重建为新数据，新首屏也必为新数据。
        AutoRepair::delete_history_at(tmp.path(), 3).unwrap();
        invalidate_repair_history_view_in_cache(&cache);
        assert!(cache.lock().unwrap().current.is_none());
        let after_delete_old_vid = repair_history_page_in_cache(
            &cache,
            Some(p1.view_id),
            Some(7),
            Some(7),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_ne!(after_delete_old_vid.view_id, p1.view_id);
        assert_eq!(after_delete_old_vid.total, 39, "删除后重建读取最新总数");
        assert_eq!(
            after_delete_old_vid.records[0].thread_id,
            "synthetic-thread-0039"
        );

        // 清空成功后失效旧 view：旧 viewId 与新首屏都得到空历史且不残留快照。
        AutoRepair::clear_history(tmp.path()).unwrap();
        invalidate_repair_history_view_in_cache(&cache);
        let after_clear_old_vid = repair_history_page_in_cache(
            &cache,
            Some(after_delete_old_vid.view_id),
            Some(7),
            Some(7),
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_eq!(after_clear_old_vid.total, 0);
        assert!(after_clear_old_vid.records.is_empty());
        assert_eq!(after_clear_old_vid.next_start, None);
        assert!(cache.lock().unwrap().current.is_none());
        let fresh_home = repair_history_page_in_cache(
            &cache,
            None,
            Some(0),
            None,
            make_build(tmp.path().to_path_buf(), build_calls.clone()),
        );
        assert_eq!(fresh_home.total, 0);
        assert!(fresh_home.records.is_empty());
        assert!(cache.lock().unwrap().current.is_none());
    }

    #[test]
    fn production_page_snapshot_preserves_original_project_fields_and_order() {
        let tmp = HistTmpDir::new();
        let mut items: Vec<RepairRecord> = (0..12).map(rec).collect();
        for (i, r) in items.iter_mut().enumerate() {
            r.project = Some(format!("历史原项目-{i}"));
            r.project_source = Some("assignment".to_string());
        }
        write_history_file(tmp.path(), &items);
        let before_bytes = std::fs::read(tmp.path().join("repair-history.jsonl")).unwrap();

        let snap = build_history_page_snapshot(tmp.path());
        assert_eq!(snap.len(), items.len());
        for (idx, r) in snap.iter().enumerate() {
            let expected_idx = items.len() - 1 - idx;
            assert_eq!(r.thread_id, format!("synthetic-thread-{expected_idx:04}"));
            assert_eq!(
                r.project.as_deref(),
                Some(format!("历史原项目-{expected_idx}").as_str())
            );
            assert_eq!(
                r.project_source.as_deref(),
                Some("assignment"),
                "保留历史原 projectSource 不重投影"
            );
        }
        assert_eq!(
            std::fs::read(tmp.path().join("repair-history.jsonl")).unwrap(),
            before_bytes,
            "分页快照不改写历史文件"
        );
    }
}
