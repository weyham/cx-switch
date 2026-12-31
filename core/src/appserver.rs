//! Codex app-server 官方客户端（stdio JSON-RPC）。
//!
//! 用途：离线修复（模型 / cwd 覆盖）——spawn 桌面版捆绑的
//! `codex.exe app-server`，initialize 握手后顺序收发请求，用毕即关。
//! 协议行为以官方 app-server 实际响应为准（匿名读取公开仓 Releases）。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

/// 抑制子进程控制台窗口（GUI 主进程拉起控制台子系统进程时，Windows 会分配
/// 一个可见 CMD 窗口；stdio 管道不受该标志影响）。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const CLIENT_NAME: &str = "halcyon";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 隔离环境启动 app-server 时禁用插件/远端市场/工具推荐，避免后台拉起外部子进程与临时目录句柄占用。
pub(crate) const ISOLATED_DISABLE_ARGS: &[&str] = &[
    "--disable",
    "plugins",
    "--disable",
    "plugin_discovery_prefetch",
    "--disable",
    "remote_plugin",
    "--disable",
    "apps",
    "--disable",
    "tool_suggest",
];

/// 在桌面安装目录下找最新的捆绑 `codex.exe`
///（`bin\<hash>\codex.exe`，按 mtime 取最新）。
pub fn find_codex_exe(install_root: &Path) -> Option<PathBuf> {
    let bin_dir = install_root.join("bin");
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(bin_dir).ok()?.flatten() {
        let exe = entry.path().join("codex.exe");
        if exe.is_file() {
            let mtime = exe
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            candidates.push((mtime, exe));
        }
    }
    candidates.sort_by_key(|(mtime, _)| *mtime);
    candidates.pop().map(|(_, exe)| exe)
}

/// Windows 桌面版的默认安装根。
#[cfg(windows)]
pub fn default_install_root() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("OpenAI").join("Codex"))
}

#[cfg(not(windows))]
pub fn default_install_root() -> Option<PathBuf> {
    None
}

/// 短生命周期客户端：一个实例只做一轮修复操作。
pub struct AppServerClient {
    child: Child,
    stdin: ChildStdin,
    inbox: Receiver<Value>,
    pending: VecDeque<Value>,
    next_id: u64,
}

impl AppServerClient {
    /// 子进程 pid。修复循环在"Codex 是否在运行"的判定里必须排除自己拉起的
    /// app-server——它同样是 `codex.exe`，否则会被误判成用户在跑 Codex，
    /// 导致每轮只处理一条就中止（表现为"每 3 秒修一个 + 一堆通知"）。
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// 非阻塞检测子进程是否仍在运行：`Ok(None)` 存活，`Ok(Some(_))` 已退出，`Err` 查询失败（调用方按不可用处理）。
    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    /// spawn `codex.exe app-server --listen stdio://` 并启动读循环。
    pub fn spawn(codex_exe: &Path, cwd: &Path) -> Result<Self, String> {
        Self::spawn_with_env(codex_exe, cwd, &[])
    }

    /// 与 [`Self::spawn`] 相同，但向子进程注入显式环境变量（如隔离 `CODEX_HOME`）。
    /// 调用方传入的键值仅作用于该子进程，不影响当前进程环境。
    pub fn spawn_with_env(
        codex_exe: &Path,
        cwd: &Path,
        envs: &[(String, String)],
    ) -> Result<Self, String> {
        Self::spawn_with_args(codex_exe, cwd, envs, &[])
    }

    /// 与 [`Self::spawn_with_env`] 相同，并透传 `app-server` 额外 CLI 参数（如 `--disable` 特性）。
    pub fn spawn_with_args(
        codex_exe: &Path,
        cwd: &Path,
        envs: &[(String, String)],
        extra_args: &[&str],
    ) -> Result<Self, String> {
        Self::spawn_with_prefix_args(codex_exe, cwd, envs, &[], extra_args, REQUEST_TIMEOUT)
    }

    /// 与 [`Self::spawn_with_args`] 相同，但为 `initialize` 握手指定有界超时（只读短请求场景避免长等待）。
    pub fn spawn_with_args_timeout(
        codex_exe: &Path,
        cwd: &Path,
        envs: &[(String, String)],
        extra_args: &[&str],
        init_timeout: Duration,
    ) -> Result<Self, String> {
        Self::spawn_with_prefix_args(codex_exe, cwd, envs, &[], extra_args, init_timeout)
    }

    /// 以指定 `model_provider` 启动 app-server：在 `app-server` 子命令前传 `-c model_provider="..."`。
    /// 官方 `thread/resume` 校验任务持久化 provider 与进程当前 `model_provider`（而非 RPC `modelProvider`），
    /// 全局默认 provider 与任务不一致时必须用此方式才能官方恢复同提供商模型切换。
    pub fn spawn_for_provider(
        codex_exe: &Path,
        cwd: &Path,
        envs: &[(String, String)],
        provider: &str,
    ) -> Result<Self, String> {
        #[cfg(test)]
        TEST_SPAWN_PROVIDER_ARGS.with(|v| v.borrow_mut().push(provider.trim().to_string()));
        let provider = provider.trim();
        if provider.is_empty()
            || !provider
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err("提供商标识不合法".to_string());
        }
        let cli_value = format!("model_provider=\"{provider}\"");
        Self::spawn_with_prefix_args(
            codex_exe,
            cwd,
            envs,
            &["-c", cli_value.as_str()],
            &[],
            REQUEST_TIMEOUT,
        )
    }

    fn spawn_with_prefix_args(
        codex_exe: &Path,
        cwd: &Path,
        envs: &[(String, String)],
        prefix_args: &[&str],
        extra_args: &[&str],
        init_timeout: Duration,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(codex_exe);
        cmd.args(prefix_args)
            .args(["app-server", "--listen", "stdio://"])
            .args(extra_args.iter())
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn app-server 失败: {e}"))?;
        let stdin = child.stdin.take().ok_or("无法获取 app-server stdin")?;
        let stdout = child.stdout.take().ok_or("无法获取 app-server stdout")?;
        let (tx, rx) = channel::<Value>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
            }
        });
        let mut client = Self {
            child,
            stdin,
            inbox: rx,
            pending: VecDeque::new(),
            next_id: 0,
        };
        client.initialize_with_timeout(init_timeout)?;
        Ok(client)
    }

    fn initialize_with_timeout(&mut self, timeout: Duration) -> Result<(), String> {
        self.request_with_timeout(
            "initialize",
            json!({
                "clientInfo": {
                    "name": CLIENT_NAME,
                    "title": "Codex Switch",
                    "version": CLIENT_VERSION,
                }
            }),
            timeout,
        )
        .map(|_| ())?;
        self.write(&json!({ "method": "initialized" }))
    }

    fn write(&mut self, msg: &Value) -> Result<(), String> {
        let line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("写入 app-server 失败: {e}"))
    }

    /// 发送请求并等待匹配 id 的响应；期间的通知按需回调收集。
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.request_with_timeout(method, params, REQUEST_TIMEOUT)
    }

    /// 发送请求并等待对应 id 响应；期间到达的通知缓存到 `pending`，供后续通知等待读取。
    pub fn request_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({ "method": method, "params": params, "id": id }))?;
        let deadline = Instant::now() + timeout;
        loop {
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                return Err(format!("app-server 请求超时: {method}"));
            }
            let msg = self
                .inbox
                .recv_timeout(remain)
                .map_err(|_| format!("app-server 请求超时: {method}"))?;
            if msg.get("id").and_then(Value::as_u64) != Some(id) {
                // 缓存通知供 turn/completed 等异步完成通知读取；限制上限防无限增长。
                if msg.get("method").is_some() {
                    if self.pending.len() >= 1024 {
                        self.pending.pop_front();
                    }
                    self.pending.push_back(msg);
                }
                continue;
            }
            if let Some(error) = msg.get("error") {
                return Err(format!(
                    "app-server {method} 返回错误: {}",
                    error.get("message").and_then(Value::as_str).unwrap_or("?")
                ));
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// `thread/resume` 带模型 / cwd 覆盖：Codex 在 rollout 末尾追加官方
    /// `thread_settings_applied`，后续 turn 粘性生效（spike 已验证）。
    pub fn resume_with_overrides(
        &mut self,
        thread_id: &str,
        model: Option<&str>,
        provider: Option<&str>,
        cwd: Option<&str>,
    ) -> Result<(), String> {
        self.resume_with_overrides_timeout(thread_id, model, provider, cwd, REQUEST_TIMEOUT)
    }

    /// 与 [`Self::resume_with_overrides`] 相同，使用显式超时并返回结果一致性校验。
    pub fn resume_with_overrides_timeout(
        &mut self,
        thread_id: &str,
        model: Option<&str>,
        provider: Option<&str>,
        cwd: Option<&str>,
        timeout: Duration,
    ) -> Result<(), String> {
        let result = self.request_with_timeout(
            "thread/resume",
            resume_params(thread_id, model, provider, cwd),
            timeout,
        )?;
        if result.pointer("/thread/id").and_then(Value::as_str) != Some(thread_id)
            || model.is_some_and(|m| result.get("model").and_then(Value::as_str) != Some(m))
            || provider
                .is_some_and(|p| result.get("modelProvider").and_then(Value::as_str) != Some(p))
        {
            return Err("app-server 返回的任务、提供商或模型与目标不一致".into());
        }
        if let Some(expected) = cwd {
            let actual = result
                .get("cwd")
                .or_else(|| result.pointer("/thread/cwd"))
                .and_then(Value::as_str);
            let matches = actual
                .and_then(|actual| Path::new(actual).canonicalize().ok())
                .zip(Path::new(expected).canonicalize().ok())
                .is_some_and(|(a, b)| a == b);
            if !matches {
                return Err("app-server 返回的工作目录与目标不一致".into());
            }
        }
        Ok(())
    }

    /// 官方 `turn/start` 发送最小测试指令并等待对应 `turn/completed` 且 `status == "completed"`。
    /// 只验证本地协议完成状态，不返回也不记录模型回复内容。
    pub fn run_turn_and_wait(
        &mut self,
        thread_id: &str,
        prompt: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        let start = self.request_with_timeout(
            "turn/start",
            json!({
                "threadId": thread_id,
                "input": [{ "type": "text", "text": prompt, "text_elements": [] }]
            }),
            timeout.min(Duration::from_secs(30)),
        )?;
        let turn_id = start
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let deadline = Instant::now() + timeout;
        loop {
            let next = self.pending.pop_front().map(Ok).unwrap_or_else(|| {
                let remain = deadline.saturating_duration_since(Instant::now());
                if remain.is_zero() {
                    return Err("等待官方 turn/completed 超时".to_string());
                }
                self.inbox
                    .recv_timeout(remain)
                    .map_err(|_| "等待官方 turn/completed 超时".to_string())
            })?;
            if next.get("method").and_then(Value::as_str) != Some("turn/completed") {
                continue;
            }
            let params = &next["params"];
            if params.get("threadId").and_then(Value::as_str) != Some(thread_id) {
                continue;
            }
            if let Some(expected) = turn_id.as_deref() {
                if params.pointer("/turn/id").and_then(Value::as_str) != Some(expected) {
                    continue;
                }
            }
            let status = params
                .pointer("/turn/status")
                .and_then(Value::as_str)
                .unwrap_or("");
            return if status == "completed" {
                Ok(())
            } else {
                Err(format!("官方 turn 未完成（状态：{status}）"))
            };
        }
    }

    /// 官方 `thread/archive`：`{"threadId": "<string>"}`。
    pub fn archive_thread(&mut self, thread_id: &str) -> Result<(), String> {
        self.request("thread/archive", archive_params(thread_id))
            .map(|_| ())
    }

    /// 官方 `thread/unarchive`：`{"threadId": "<string>"}`。
    pub fn unarchive_thread(&mut self, thread_id: &str) -> Result<(), String> {
        self.request("thread/unarchive", unarchive_params(thread_id))
            .map(|_| ())
    }

    /// 官方 `thread/delete`：`{"threadId": "<string>"}`。
    pub fn delete_thread(&mut self, thread_id: &str) -> Result<(), String> {
        self.request("thread/delete", delete_params(thread_id))
            .map(|_| ())
    }

    /// 官方 `thread/name/set`：`{"threadId": "<string>", "name": "<string>"}`。
    pub fn set_thread_name(&mut self, thread_id: &str, name: &str) -> Result<(), String> {
        self.request("thread/name/set", set_name_params(thread_id, name))
            .map(|_| ())
    }
}

/// 构造 `thread/archive` 参数（schema required: `["threadId"]`）。
pub fn archive_params(thread_id: &str) -> Value {
    json!({ "threadId": thread_id })
}

/// 构造 `thread/unarchive` 参数（schema required: `["threadId"]`）。
pub fn unarchive_params(thread_id: &str) -> Value {
    json!({ "threadId": thread_id })
}

/// 构造 `thread/delete` 参数（schema required: `["threadId"]`）。
pub fn delete_params(thread_id: &str) -> Value {
    json!({ "threadId": thread_id })
}

/// 构造 `thread/name/set` 参数（schema required: `["name", "threadId"]`）。
pub fn set_name_params(thread_id: &str, name: &str) -> Value {
    json!({ "threadId": thread_id, "name": name })
}

/// 任务中心支持的官方批处理动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskBatchAction {
    Archive,
    Unarchive,
    Delete,
    Rename(String),
}

/// 单条批处理结果状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BatchItemStatus {
    Done,
    Failed,
    Aborted,
}

/// 单条批处理结果明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchItemOutcome {
    pub thread_id: String,
    pub status: BatchItemStatus,
    pub error: Option<String>,
    pub backup_path: Option<String>,
}

/// 批处理执行器：每项执行前都重新调用 `is_busy`；
/// 一旦检测到 Codex 桌面版启动，立即将当前及剩余所有项标记为 `Aborted`。
pub fn run_batch_with_probe<P, F>(
    thread_ids: &[String],
    mut is_busy: P,
    mut run_one: F,
) -> Vec<BatchItemOutcome>
where
    P: FnMut() -> bool,
    F: FnMut(&str) -> Result<Option<String>, String>,
{
    let mut outcomes = Vec::with_capacity(thread_ids.len());
    let mut aborted = false;
    for id in thread_ids {
        if !aborted && is_busy() {
            aborted = true;
        }
        if aborted {
            outcomes.push(BatchItemOutcome {
                thread_id: id.clone(),
                status: BatchItemStatus::Aborted,
                error: Some("检测到 Codex 已启动，已中止剩余操作".to_string()),
                backup_path: None,
            });
            continue;
        }
        match run_one(id) {
            Ok(backup_path) => outcomes.push(BatchItemOutcome {
                thread_id: id.clone(),
                status: BatchItemStatus::Done,
                error: None,
                backup_path,
            }),
            Err(err) => outcomes.push(BatchItemOutcome {
                thread_id: id.clone(),
                status: BatchItemStatus::Failed,
                error: Some(err),
                backup_path: None,
            }),
        }
    }
    outcomes
}

/// 复用单个 `AppServerClient` 串行执行官方任务管理批处理，每项前重新探测桌面版进程。
pub fn execute_batch_actions<B>(
    codex_exe: &Path,
    cwd: &Path,
    action: &TaskBatchAction,
    thread_ids: &[String],
    mut before_item: B,
) -> Result<Vec<BatchItemOutcome>, String>
where
    B: FnMut(&str) -> Result<Option<String>, String>,
{
    if crate::auto_repair::is_codex_running(&[]) {
        return Err("Codex 正在运行，请先完全退出 Codex 后再执行任务管理操作".to_string());
    }
    let mut client = AppServerClient::spawn(codex_exe, cwd)?;
    let self_pid = client.pid();
    let outcomes = run_batch_with_probe(
        thread_ids,
        || crate::auto_repair::is_codex_running(&[self_pid]),
        |thread_id| {
            let backup_path = before_item(thread_id)?;
            match action {
                TaskBatchAction::Archive => client.archive_thread(thread_id)?,
                TaskBatchAction::Unarchive => client.unarchive_thread(thread_id)?,
                TaskBatchAction::Delete => client.delete_thread(thread_id)?,
                TaskBatchAction::Rename(name) => client.set_thread_name(thread_id, name)?,
            }
            Ok(backup_path)
        },
    );
    Ok(outcomes)
}

/// 只请求恢复状态和元数据，省略响应中的 thread.turns。
pub fn resume_params(
    thread_id: &str,
    model: Option<&str>,
    provider: Option<&str>,
    cwd: Option<&str>,
) -> Value {
    let mut params = json!({ "threadId": thread_id, "excludeTurns": true });
    if let Some(model) = model {
        params["model"] = Value::String(model.to_string());
    }
    if let Some(provider) = provider {
        params["modelProvider"] = Value::String(provider.to_string());
    }
    if let Some(cwd) = cwd {
        params["cwd"] = Value::String(cwd.to_string());
    }
    params
}

impl Drop for AppServerClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
thread_local! {
    static TEST_SPAWN_PROVIDER_ARGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn reset_test_spawn_for_provider() {
    TEST_SPAWN_PROVIDER_ARGS.with(|v| v.borrow_mut().clear());
}

#[cfg(test)]
pub(crate) fn test_spawn_for_provider_args() -> Vec<String> {
    TEST_SPAWN_PROVIDER_ARGS.with(|v| v.borrow().clone())
}

/// 供测试使用的 JSON-RPC id 匹配逻辑（与传输解耦）。
pub fn response_matches(msg: &Value, id: u64) -> bool {
    msg.get("id").and_then(Value::as_u64) == Some(id)
        && (msg.get("result").is_some() || msg.get("error").is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_action_params_match_verified_app_server_schemas() {
        assert_eq!(archive_params("tid-1"), json!({ "threadId": "tid-1" }));
        assert_eq!(unarchive_params("tid-2"), json!({ "threadId": "tid-2" }));
        assert_eq!(delete_params("tid-3"), json!({ "threadId": "tid-3" }));
        assert_eq!(
            set_name_params("tid-4", "新标题"),
            json!({ "threadId": "tid-4", "name": "新标题" })
        );
    }

    #[test]
    fn batch_runner_aborts_remaining_items_when_probe_flips_busy() {
        let ids = vec!["t1".to_string(), "t2".to_string(), "t3".to_string()];
        let mut checks = 0usize;
        let outcomes = run_batch_with_probe(
            &ids,
            || {
                checks += 1;
                checks >= 2
            },
            |id| Ok(Some(format!("backup-{id}"))),
        );
        assert_eq!(outcomes.len(), 3);
        assert_eq!(outcomes[0].status, BatchItemStatus::Done);
        assert_eq!(outcomes[0].backup_path.as_deref(), Some("backup-t1"));
        assert_eq!(outcomes[1].status, BatchItemStatus::Aborted);
        assert_eq!(outcomes[2].status, BatchItemStatus::Aborted);
        assert!(outcomes[1]
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Codex 已启动")));
    }

    #[test]
    fn batch_runner_continues_after_single_item_failure() {
        let ids = vec!["t1".to_string(), "t2".to_string(), "t3".to_string()];
        let outcomes = run_batch_with_probe(
            &ids,
            || false,
            |id| {
                if id == "t2" {
                    Err("备份失败".to_string())
                } else {
                    Ok(None)
                }
            },
        );
        assert_eq!(outcomes[0].status, BatchItemStatus::Done);
        assert_eq!(outcomes[1].status, BatchItemStatus::Failed);
        assert_eq!(outcomes[1].error.as_deref(), Some("备份失败"));
        assert_eq!(outcomes[2].status, BatchItemStatus::Done);
    }
}
