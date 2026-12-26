# Codex Switch (CXS)

[![CI](https://github.com/weyham/cx-switch/actions/workflows/build.yml/badge.svg)](https://github.com/weyham/cx-switch/actions/workflows/build.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/weyham/cx-switch)](https://github.com/weyham/cx-switch/releases)

**Codex Switch**（简称 **CXS**）是一个常驻系统托盘的本地 HTTP 代理与任务修复工具，适用于 Codex Desktop / CLI：

- 将不同上游服务（DeepSeek / Kimi / GLM / 兼容 Responses 端点）聚合为一个本地入口，按模型 ID 精确分流；
- 在本机加密托管各上游的 API Key，隔离官方登录态与第三方凭据；
- 在请求出口实时规范化不兼容的 Responses 条目，避免上游拒绝整个会话；
- 提供按需的离线任务修复、跨提供商会话迁移、历史备份清理与本地兼容自检。

---

## 核心功能

### 1. 聚合模型路由、多 Key 管理与实时用量浮窗
- 统一暴露本地地址 `http://127.0.0.1:8788/v1`，模型 ID 格式为 `hcy-<entry_key>/<real_model>`；
- 支持为同一模型配置多个入口与独立 API Key，通过自定义显示名清晰区分；
- 支持按入口一键拉取上游模型列表并勾选合并，默认上下文窗口为 `1,000,000`（1M）；
- 可拖动调整入口顺序，决定 `/v1/models` 目录展示优先级；
- 主面板用量页与左键托盘无边框浮窗共用进度条与时间节奏基准线，支持展示全部已启用入口、单入口刷新与「已用 % / 剩余 %」同步切换。

### 2. 本地受控 API Key 存储
- 各上游 API Key 独立保存在 `secrets.json`（与 `config.json` 分离）：Windows 使用当前用户作用域 DPAPI 加密，macOS/Unix 使用目录 `0700` / 文件 `0600` 权限；
- 面板界面与导出的入口配置仅包含配置状态与掩码，不包含明文密钥；
- 转发请求时移除入站认证头，并注入目标入口对应的 API Key；缺失密钥或无效请求会被拒绝。

### 3. 请求出口实时兼容改写
- 在转发前实时规范化六类常见不兼容条目：缺 `call_id` 的孤儿输出、多智能体消息（`agent_message`）、旧格式 `web_search_call`、工具回合乱序/缺失结果、空文本/空推理条目等，正文内容保持不变；
- 内置 `deepseek` / `kimi` / `glm` / `generic` 预设及可覆盖选项，支持多图工具结果策略、超大图片瘦身（默认保留最近 5 张）与可选加密推理字段剥离；
- 对话历史文件保持只读，改写仅发生在请求边界。

### 4. Codex 任务中心、按需修复与跨提供商迁移
- 按项目分组只读盘点本地任务（支持活跃/已归档/全部视图、自动审查开关与关键词/提供商/状态筛选），右侧详情抽屉展示分片、诊断与快捷动作；
- 在 Codex 完全退出后，通过官方 `app-server` 支持批量归档、取消归档、重命名与删除（提供删前 SHA-256 校验备份选项），并支持导出不含正文与本机路径的脱敏 JSON/CSV 报告；
- 支持粘贴任务深链（`codex://threads/…`）或 ID 定向扫描，或全量扫描并按项目勾选入队；
- 支持任意非空且不同的源/目标提供商之间进行只读迁移预检、默认目标模型解析与确认迁移，同时支持目录失效修复、血缘偏移回填、图片瘦身与投影重置；
- 排队任务仅在 Codex 完全退出后后台串行执行，改写前自动创建快照与时间戳备份；执行前可随时取消；每次执行结果写入「修复记录」。

### 5. 历史备份清理与本地兼容自检
- 「历史备份」仅扫描和管理本工具生成的迁移、图片瘦身与投影备份，支持按份数 / 天数 / 全部清理预览与确认；
- 「兼容自检」全程只读、不联网，检查本地数据库结构、全局状态、分片格式与接入配置，并可一键复制不含路径、任务 ID 或密钥的脱敏摘要。

---

## 数据流

```text
Codex Desktop / CLI
   │  http://127.0.0.1:8788/v1  (model: hcy-<entry_key>/<real_model>, auth: none)
   ▼
Codex Switch (cx-switch)  [仅监听本机回环地址]
   ├─ 路由与凭据隔离：匹配入口 → 移除入站凭据 → 注入本地加密托管的 API Key
   ├─ 出口实时改写：Responses 规范化 + 预设兼容项 + 超大图片瘦身
   ├─ 按需任务修复与任务中心：只读盘点 / 官方 app-server 批处理 / 排队修复 → 修复记录
   └─ 托盘浮窗与设置面板：左键无边框用量浮窗 / 入口管理 / 兼容自检 / 更新检查
   │
   ▼
上游服务（DeepSeek / Kimi / GLM / 其他兼容 Responses 端点）
```

---

## 三步接入 ChatGPT 桌面版

在 Codex 桌面版「**设置 → 模型提供商与网关 → 添加**」中填写：

1. **名称**：`Codex Switch`
2. **基础 URL**：`http://127.0.0.1:8788/v1`
3. **身份验证**：**无**

- 不会自动改写 `~/.codex/config.toml`，保留官方 `auth.json` 登录态；
- 在 Codex 中自行切换官方与 `Codex Switch`；
- 在面板中增删入口或模型并保存后，重启 Codex 桌面版以刷新模型列表。

> 已知限制：`multi_agent_v2` 跨提供商子任务的加密内容无法跨提供商解密，切换提供商后请在原提供商完成或重新发起此类子任务。

---

## 下载与数据目录

从 [Releases](../../releases) 下载对应平台包：

- **Windows 便携版**：`cx-switch-<tag>-windows-x64-portable.zip`（解压到可写目录运行 `cx-switch.exe`，升级时保留 `data\` 目录）
- **Windows 安装版**：`CodexSwitch-win-Setup.exe`
- **macOS 通用版**：`cx-switch-<tag>-macos-universal.dmg` 或 `.tar.gz`（未公证，首次打开请右键 → 打开，或执行 `xattr -dr com.apple.quarantine "Codex Switch.app"`）

数据目录位置：

- Windows 便携版：程序旁的 `data\` 目录
- Windows 安装版：`%APPDATA%\CodexSwitch`
- macOS：`~/Library/Application Support/CodexSwitch`

可通过启动参数 `--data-dir <path>` 指定自定义数据目录。

---

## 最小配置示例

```json
{
  "listen": "127.0.0.1:8788",
  "log_level": "info",
  "entries": {
    "ds": {
      "display_name": "DeepSeek",
      "enabled": true,
      "preset": "deepseek",
      "upstream": "https://api.deepseek.com",
      "models": [{ "id": "deepseek-chat" }]
    },
    "kimi": {
      "display_name": "Kimi",
      "enabled": true,
      "preset": "kimi",
      "upstream": "https://api.kimi.com/coding/v1",
      "models": [{ "id": "kimi-k2.5" }]
    }
  },
  "orphan_header": true
}
```

---

## 安全说明

- 代理仅监听本机回环地址（默认 `127.0.0.1:8788`），请勿配置为非回环地址或暴露到局域网/公网；
- API Key 通过系统级加密或受限文件权限本地托管，不写入日志、状态接口或导出文件；
- 日志仅记录路由名、状态码、字节数与改写计数，不记录请求/响应正文与凭据；
- 更新检查直接访问公开仓 Release 下载地址，不携带凭据，安装前执行 minisign 签名与 SHA-256 校验；
- 更多信息见 [`SECURITY.md`](SECURITY.md)。

---

## 从源码构建

环境要求：Rust **1.82+**（Windows 使用 MSVC 工具链）、Node.js **22**。

```powershell
npm ci --prefix ui
pwsh scripts\check.ps1
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check
npm --prefix ui run build
```

更多说明见 [`docs/design.md`](docs/design.md) 与 [`docs/release-protocol.md`](docs/release-protocol.md)。

## 许可

MIT，见 [`LICENSE`](LICENSE)。
