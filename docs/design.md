# 设计说明

## 平台支持

- **Windows x64 是完整支持平台**：首次下载包与应用内更新包独立；更新清单、
  制品签名、SHA-256、updater 回滚和健康探测均有验证。
- **macOS 提供 universal 便携构建**（未签名、未公证，首次打开需右键 → 打开），
  有 CI 编译与服务冒烟；实体 Mac 的完整验收仍在进行中。
## B1 · 桌面面板与托盘快照

- 桌面主面板采用左侧功能导航 + 右侧内容布局；侧栏目标宽度约 210px，右侧内容区
  在可用空间内设置最大宽度并居中，窄窗口下退化为自适应宽度。
- 关于页展示编译版本、固定 GitHub 仓库标识和更新状态。更新检查匿名读取公开仓
  Releases；缺少可信签名公钥时更新安装必须 fail closed。
- 设置保存动作明确表示会重启本地代理；设置 UI 不暴露本地配置路径。
- 托盘左键单击弹出常驻隐藏的无边框 WebView2 用量浮窗（`usage-popover.html`，约 `340px` 宽），
  按光标所在显示器工作区与 DPI 缩放贴合任务栏弹出并防越界，失焦（含短防抖）或按 `Esc` 自动收起；
  左键双击取消单击浮窗并打开主功能面板；右键保留原生操作菜单。
- 主面板用量页与托盘浮窗共用 `QuotaMeter` 组件与「已用 % / 剩余 %」展示口径（持久化于
  `config.json` 的 `usage_display`，默认 `used`）：按 `entry_order` 展示全部已启用入口
  （含未配置 Key、未查询与失败入口），套餐制支持三色告警与周期时间节奏基准线，
  余额制仅展示金额与可用状态，不渲染进度条。
- 托盘图标为 App 图标主体 + 右上角状态圆点（直径 1/8）：绿=运行、黄=闲置/无流量、
  红=未运行；流量闪烁为绿点亮帧（稳态绿）与暗帧（半透明）每 500ms 交替，无外圈。
  菜单重建哈希只含结构性内容（地址/用量区/勾选）；统计计数行就地 set_text
  更新——它每个请求都变，纳入哈希会让流量期间高频 set_menu 损坏菜单
  （实测右键无响应）。
  只显示「本次启动以来有流量的路由」：服务层按路由记录最近请求时间
  （`Stats.route_last_request_ms`），无流量路由整体不出现。

### B1a · 文件日志可用性

- 桌面版不使用 tauri-plugin-log 内建 `LogDir` 作为文件目标：它缓存 File 句柄且不提供写入
  健康状态，active 路径被外部移动/替换或写入失败时，调用方只能看到日志停更。
- 文件目标改为自研 `TrackedRotatingWriter`：每次刷新先重新打开并校验 active 路径，外部移动
  后会重新创建 `halcyon.log`，不再跟随旧句柄写离线目标；达到 10MiB 先关闭句柄、再重命名为
  `halcyon.log.<epoch_ms>.rotated`；重命名失败时继续写旧文件，不让轮转造成日志中断。
- 主日志路径写失败时立即改写相邻的 `halcyon.log.fallback`；两个路径都失败时仅保留有界内存缓冲。
  写入结果进入 `LogHealth`，`GET /health` 暴露 `log_writable`、当前模式、失败次数与最后错误。
  健康状态不包含日志正文，避免把请求内容或凭据带入接口。

## 1. 背景与边界

Codex 与 provider 之间的**唯一契约是 HTTP 请求体**。本项目的职责只有一件事：

> 请求体里出现「对上游非法、但对 Codex 内部合法」的条目时，把它改写成上游能接受的等价形态，
> 并保证语义不丢（尤其是文本正文）。

不负责：provider 路由策略、密钥管理、用量统计、会话修复脚本（这些属于周边工具）。

## 2. 四类要改写的条目

### 2.1 孤儿注入条目（跨任务消息 / 自动化 / create_thread）

Codex 记录成的形状：

```json
{"type":"function_call_output","id":"fco_...","name":"send_message_to_thread","namespace":"codex_app","output":"<codex_delegation>...</codex_delegation>"}
```

特征：**有 `name`/`namespace`，没有 `call_id`，也没有配对的 `function_call`**。

实测（DeepSeek 原生 Responses）：

| 发送形态 | 结果 |
| --- | --- |
| 原样（无 `call_id`） | 400 `missing field 'call_id'` |
| 补一个 `call_id` 但仍无配对 `function_call` | 400 `No tool call found for tool output with call_id ...` |
| 补 `function_call` + 配对 `call_id` | 200 |
| 改写成普通 `user` 消息 | 200 |

**本项目采用「改写成 user 消息」**：正文（含 `codex_delegation` 信封）逐字保留，
不伪造 assistant 的工具调用，且对「任何只实现公开规范的端点」都成立。

不合成 `function_call` 的原因：那会把一条**不是模型发出**的调用写进历史，改变语义，
且不同实现对「合成调用」的一致性没有保证。

### 2.2 旧形状的 web_search_call

不同 provider 写下的形状不同：

```json
{"type":"web_search_call","action":{"type":"search","query":"..."}}
{"type":"web_search_call","action":{"type":"search","queries":["..."]}}
```

前者是宽松/旧形状，后者是严格上游（DeepSeek）要求；DeepSeek 还要求该条目**前面紧跟一条带
`reasoning_text` 的 reasoning 条目**。实测：只把 `query` 换成 `queries` 仍可能因缺 reasoning 而 400。

结论：对严格上游，`web_search_call` 是**跨 provider 不可移植**的条目。处理策略（配置项
`web_search = "note" | "drop" | "normalize"`）：

1. `note`（默认）：把旧搜索痕迹改写成一条普通 user 消息
   `[历史记录] 本会话早期执行过一次联网搜索：<query>`，语义降到"提过一句"，不会伪造 reasoning；
   同一请求里出现超过 `web_search_note_max`（默认 20）条时**自动退化为 `drop`**，避免刷屏；
2. `drop`：直接移除该条目（搜索结论通常已在后续 assistant 消息里）；
3. `normalize`：`query` → `queries`，并在必要时补最小 reasoning 占位，保留结构化搜索语义。
   实测这条路要求"reasoning 必须带 `reasoning_text`"，合成占位有被上游拒绝的风险，故不做默认。

### 2.3 工具回合中的夹层与缺结果

部分严格上游（已实测 DeepSeek Responses）按「工具回合」校验历史：一个
`function_call` 的匹配 `function_call_output` 必须处于同一个回合内；如果中间夹入
`reasoning`、`message` 等非工具条目，上游会把回合视为已关闭，并报
`No tool output found for tool call <call_id>`，即使 output 实际出现在后面。

另一种历史损坏是 Codex 在工具调用落盘后、结果落盘前被中断，产生只有
`function_call`、没有 `function_call_output` 的条目；后续恢复时客户端会补
`aborted` 占位，但不同版本行为不完全一致。

本项目的处理规则：

- 已有匹配 output，但中间夹入非 `function_call` / `function_call_output` 条目：
  保持所有正文不变，把 output 移动到该 call 之后，夹层条目顺延到 output 之后；
- 单个 `function_call` 没有 matching output：紧跟 call 补一个
  `function_call_output { output: "aborted" }`，稳定 id 由 call_id 派生；
- 正常紧邻 pairing，以及「连续 call + 连续 output」的并行调用顺序不改；
- 规则只在发现上述非法形状时触发，失败时继续按原请求透传并记日志。

工具名为空（缺失、`null`、空串或纯空白）的 `function_call` 单独在出口归一为普通 `user`
说明消息（`input_text` 明确「历史工具调用未执行（工具名为空）」并逐字保留原 `arguments`），
其可明确归属的 `function_call_output` 同步转为说明文本并逐字保留原 `output`（非空 `call_id`
匹配且未被正常 name 调用占用时按序配对；空 `call_id` 按原始顺序配对且仅命中空 name 调用，
无前置未配对调用的输出不猜测归属）：

- 不猜测或补写工具名，不为空 name 调用伪造成功/失败（`aborted`）输出；
- 说明消息统一插在当前连续工具块之后，不切断正常并行 calls 与 outputs 的相邻配对；
- `name` 正常但仅 `call_id` 为空的工具调用属于合法形状，完全不改写；
- 转换幂等且只作用于当次出站请求体，不改 rollout；计数见 `empty_function_names_normalized`。

### 2.4 空文本条目（空 final_answer 消息与跨 provider 加密 reasoning）

两类「上游读到空 assistant 内容」的历史条目：

1. **空 final_answer 消息**：部分模型返回 `content` 全部文本 part 均为空串的
   assistant 消息（实测产生多条
   `{"content":[{"type":"output_text","text":""}]}` 并落盘）；
2. **跨 provider 加密 reasoning**：历史里可能存在的 `encrypted_content` reasoning
   条目（`content` 为空数组）。密文只有原加密方可解，Kimi / DeepSeek / GLM 读到的是
   空 assistant 内容（实测触发 Kimi 报
   `400 message at position N with role 'assistant' must not be empty`）。

Codex 原样重放历史时，严格上游（Kimi `/responses`）会拒绝整个请求：
`400 Invalid request: text content is empty`（DeepSeek 对空文本宽容，
因此同一份历史换模型后才暴露）。

处理规则：请求出口丢弃

- 「所有 content part 均为文本类型且 text 为空串」的 message 条目（至少含一个 part）；
- content / summary 中没有任何可读文本的 reasoning 条目；

对于 `message.content`、`function_call_output.output`、`custom_tool_call_output.output`
为数组的条目，若同时包含空文本分片（`input_text` / `output_text` / `text` 且 `text == ""`）
与至少 1 个非空文本或非文本分片，则仅剔除空文本分片，保留其余全部内容与工具配对关系。
若工具输出的所有分片均为空文本，则保留原条目以免破坏 `call_id` 配对。
空条目与空文本分片不携带任何对目标上游可读的信息，剔除零语义损失；不合成占位文本，避免编造历史。

另一类跨 provider 残留是 `encrypted_content: "<UUID>-<序号>"` 式的 provider
本地引用。它不是不透明密文，换 provider 后不可验证；如果同条 reasoning 已有
可读 `content` / `summary`，请求出口只删除这个引用并保留明文，避免丢失语义。
正常 provider 返回的不透明长加密 blob 不动。

### 2.4.3 图片工具结果的上游兼容

Kimi 的 Responses → Chat Completions 转换要求并行工具调用按「连续 call、
连续同序 output」排列，且多图片工具结果回放兼容性不稳定。Kimi 路由先统一
工具回合顺序，再把多个 `input_image` 结果转成文本占位；单张图片保持原始
multimodal 形状。其他 provider 保持原始形状。

### 2.4.2 实时修正与静态修复的分野

常规内容兼容由请求出口处理。跨提供商迁移可追加新的有效上下文和设置记录，
保留原始历史前缀。提供商迁移与常规模型修复共用离线队列。

**分野表**：

| 类别 | 规则 | 归属 |
|---|---|---|
| 空文本消息 / 空 reasoning / 本地加密 reasoning 引用 / agent_message / 旧形状搜索 / 孤儿注入 / 空工具名 function_call / 工具回合 | 上游兼容性 | 仅实时（出口改写） |
| 超大图片条目（view_image base64） | 上游体积限制 | 实时（出口瘦身）+ 离线（rollout 占位替换，血缘回填联动） |
| 模型权威记录追加 | Codex 恢复语义 | 静态（append-only，优先 app-server resume 官方路径） |
| 血缘偏移回填 | Codex 启动校验元数据 | 静态（只改首行偏移字段） |
| 目录失效 roots | 应用配置状态 | 静态（全局状态，备份+原子写） |

修复页显示可执行项和仅供诊断的冲突。可迁移项手动提交前需要确认任务和目标提供商。

### 2.4.4 桌面进程与模型修复协议

桌面版关闭窗口后可能仍在运行。Halcyon 检测 ChatGPT 主进程、Codex CLI 和外部
app-server，等待会话写入者退出。ChatGPT 辅助进程按启动参数过滤，Halcyon 自己启动的
app-server 按 PID 排除。每项执行前重新检测。

同提供商模型修复（非跨提供商迁移）以**任务当前提供商**（状态库 `model_provider` 优先，缺失时回退活动分片
权威设置）为目标提供商，与全局默认 `model_provider` 变化解耦：目标模型须与任务当前提供商兼容；显式目标
还须与显式目标提供商前缀兼容（不兼容直接失败且不改文件），非显式目标须仍在任务当前提供商的可用模型目录中
（不存在则单项跳过，不清空或中止整批）。显式目标提供商与任务当前提供商不同且未走迁移时跳过不改，跨提供商
切换统一走「更改提供商」迁移。

官方 `thread/resume` 会校验任务持久化提供商与进程当前 `model_provider` 配置一致，因此同提供商模型修复按
目标任务提供商以 `-c model_provider="<任务提供商>"`（位于 `app-server` 子命令前）启动独立 `app-server`
（注入目标 `CODEX_HOME`），传 `model` 与任务 `modelProvider` 调用 `thread/resume`（`excludeTurns: true`），
核对返回的任务、模型与提供商；连续同提供商模型项仅在 `try_wait` 检活仍存活时复用该 `app-server` 进程，进程已退出或状态查询异常、任务提供商变化、进入非模型修复项、任一 `resume` 出错或官方拒绝后均释放 client 并由下一项重建（官方拒绝不强复用，本项结果不盲重试），批次结束释放。每项执行前重测桌面版未运行；写入者冲突时仅推迟该任务
30 秒，其余任务继续。
服务端明确拒绝（如提供商不一致、子任务不可恢复或活跃写入者冲突）时不走自研强改；仅在找不到
`codex.exe` 或 `app-server` 进程启动失败时回退至本地快路径追加修复，并在日志与修复记录中
注明回退原因。结果和耗时进入修复记录。

### 2.4.5 提供商迁移

- 跨提供商迁移允许任意非空且不同的源/目标提供商（`source != target`），支持安全重构已知结构的
  `retained_context` / `guardian_history` / `resume_metadata`（`guardian_history` 使用独立工具配对
  状态剥离推理、本地记录与不完整工具条目；`resume_metadata` 按后续 `task_started`、`dynamic_tools_updated`
  与目标模型刷新；主回放干净但 `guardian_history` 含需清洗条目时仍生成新检查点）；遇到未知顶层键、
  非法类型、未知 `guardian_history` 条目类型，以及归档、自动审查、非叶子 `.jsonl.zst` 分片或 Codex 运行态时，
  仍保守拦截；复杂检查点判定与迁移规划复用同一校验函数，并以最新有效 `compacted` 记录为准（活动分片内后续
  干净检查点覆盖早期复杂字段；仅当活动分片无 `compacted` 时沿 `history_base` 截止点截断后向祖先回溯并防环保护）；
  默认目标模型按当前活跃提供商解析（`halcyon` 按 `entry_order` 优先选择已配置 API Key 的首个模型；
  `openai` 优先通过隔离 `CODEX_HOME` 调用官方 `codex app-server` 的 `model/list` 获取 picker 可见候选（映射 `id`/`displayName`/`real_model`，
  绝不把 `default` 别名当真实模型），兼容的 `config.toml` 模型优先默认选中并置顶，接口失败或空列表时回退 `config.toml` 与 `models_cache.json`；
  其他自定义提供商沿用原 `config.toml` 规则）。
- 独立「更改提供商」支持将选中任务切换至 Codex 已登记的任意提供商（含与全局默认不同的目标）或同提供商切换模型，
  入队完成后按原因汇总记录跳过数量（不含正文、凭据、本机路径或真实线程 ID）。
- 任务中心对本地 `state_5.sqlite`、`.codex-global-state.sqlite` 与会话分片保持纯只读盘点，
  精确区分跨任务父分片引用与同线程续写引用；归档、取消归档、重命名与删除统一通过官方
  `codex.exe app-server` JSON-RPC（`thread/archive`、`thread/unarchive`、`thread/delete`、
  `thread/name/set`）在 Codex 完全退出后执行，批处理每项前重测进程，支持可选的 SHA-256
  校验删前备份（`deleted-backups/`）及脱敏 JSON/CSV 报告导出。
- 队列保留源提供商，写入前复核当前配置和进程。迁移先于同批模型修复，按任务串行执行。
  继续对话时，Codex 会把有效回放发往目标提供商。迁移本身在本地完成。
- 预检从只读状态索引定位活动分片，校验分片归属，沿血缘边界读取普通和 Zstandard 压缩的
  历史前缀。遇到压缩事件按替换历史重新统计消息、推理和工具配对。
  回放重建识别 Codex 内部的 `additional_tools`、`configuration_update` 和
  `inter_agent_communication_metadata` 记录，但不将响应项目中的内部记录发送给模型提供商。
  旧格式设置快照可由后续有效权威设置取代；最新设置无法识别时仍中止迁移。
  血缘字节偏移落在记录中间时，仅在 ordinal 连续且边界唯一可证的情况下按 ordinal 校准；
  序号缺失、真正回退或边界不连续仍中止，不改写旧分片；工具调用与结果可共享 ordinal。
  历史通过回放检查后，预检复用迁移计划校验并显示具体阻塞原因。窗口 ID 保留原有字符串或对象格式。
  预检、权威读取与追加检查点编码统一采用 64 MiB 单条记录上限（文件总上限保持 512 MiB，Zstandard 解压窗口上限 `2^26`）。
- 写入限定为已识别的 `state_5.sqlite` 索引和活动分片结构。在原文件旁生成带时间戳的
  一致数据库快照及分片备份，保留原任务 ID 和项目归属。目录失效时要求唯一有效的项目根。
- 迁移保留有效历史中的消息及完整工具对。需要隔离原提供商推理或不完整工具记录时，
  追加 `compacted` 检查点，再追加 `thread_settings_applied`。旧记录在原始历史中保留。
  结构未知、历史链异常、超出资源上限时停止该项。
- SQLite 事务和文件追加通过迁移标记协调。若发生错误，仅在原始前缀和追加部分均可核实、
  写入条件仍满足时回滚。无法确认安全恢复时保留标记并暂停后续写入。迁移记录反映本地校验，
  真实请求结果以目标提供商响应为准。

### 2.4.1 agent_message 归一

Codex 0.160 多智能体（multi-agent v2）把代理间消息以 `response_item`、
type=`agent_message` 落盘（带 author/recipient 协议包装）。重建请求 input 时
原样带上，严格上游（Kimi `/responses` 实测）拒绝整个请求：
`item type "agent_message" is not supported`。

出口改写与离线修复同源第六类规则：`agent_message` → assistant `message`，
content 各文本 part 原样映射为 `output_text`（正文逐字保留；协议信封已完整
复制在正文文本里，不带入上游）。请求日志与 `/health` 计数：`agent_msg` /
`agent_messages_normalized`。

### 2.5 模型与提供商诊断

扫描按线程聚合。列表、详情与扫描统一优先使用状态索引指定的 `rollout_path`（`.jsonl` 精确文件存在优先，缺失回退同名 `.jsonl.zst`），未指定或磁盘均不存在时统一回退 `(mtime, path)` 最新分片；任务当前 `model`/`model_provider` 与 `recentKeyLabel` 当前入口均按同一活动分片解析。
模型取活动分片最后一条可解析的 `thread_settings_applied`，缺失时取最后一条
`turn_context.model`。提供商单独对照索引与设置记录，创建时的提供商只作后备。
索引和活动分片的绑定冲突时停止自动迁移。

提供商与模型状态只对照任务自身当前提供商，不因与全局默认 `model_provider` 不同而标故障；任务中心、统一修复扫描与模型诊断共用同一判定：

- **提供商不存在**（`providerIssueKind = "missing"`）：任务 provider 不在合法集合中（OpenAI 官方、Halcyon 及 `config.toml` 的 `[model_providers.*]` 已登记项之外，如遗留未登记的 `custom`）；`providerMismatch` 携带该 provider 标识，不叠加 `modelMismatch`。
- **提供商失效**（`providerIssueKind = "unavailable"`）：provider 已知/已登记但配置不可用（如 `halcyon` 缺少代理 `base_url`）；`providerMismatch` 携带该 provider 标识，不叠加 `modelMismatch`。
- **模型失效**（`providerMismatch` 与 `providerIssueKind` 均为空，`modelMismatch` 携带模型名）：模型与任务 provider 前缀不兼容，或在任务 provider 下不可用。任务当前 provider 取 `state_5.model_provider`（非空优先）回退活动分片权威 provider；判模型取活动分片最后一条有效 `thread_settings_applied.model` → 最后一条 `turn_context.model` → `state_5.model` 回退，`info` 缺失时只判提供商问题不报模型问题。只读扫描（任务中心与统一扫描）目录未知时不误报：Halcyon 以当前启用入口路由模型集合为准，`openai` 在活跃 provider 为 openai 时取非 `hcy-` 目录与 `models_cache` 候选，非 openai 活跃时只取 `models_cache` 候选（不借其它 provider 目录；空集合时只校验前缀），其它已登记非默认自定义源未提供独立目录时只校验前缀兼容；同一任务结论不随全局默认 provider 改变而翻转。非显式同提供商模型修复**执行**与扫描分开，必须取得该任务 provider 的正证据才写入，执行证据统一走 `ModelInfoCache`（有界读取与 active profile 的目录/provider/模型覆盖语义）：`ModelInfoCache.get()` 为 `None`（如目录超 32 MiB、读取失败、配置非法或 active profile 缺失）一律 fail closed 跳过。Halcyon 在已安装 live 路由回调时只取实时回调结果，回调返回 `None` 或异常同样 fail closed（不回退批初静态快照或磁盘目录）；未安装 live 回调时保留纯测试静态来源，再未注入时取 Halcyon 目录文件集合。OpenAI 遵循 active profile 的目录覆盖与 `models_cache` 语义（不借非活跃 provider 目录）；自定义 provider 仅在 active profile 解析后的 provider 为该自定义源时采用其目录证据，无明确归属目录时不借全局目录或无归属 `models_cache`（`models_cache` 无 provider 归属标识仅作 openai 候选，自定义源无正证据跳过）。批次内每项及写前 guard 均经 `ModelInfoCache` 与最新 live 路由来源复核，不在批次初固化模型快照。显式指定模型目标的安全路径不变；执行前目标一致性复核（`thread_provider_mismatch`）保持独立。
- 跨提供商迁移资格使用独立的源 provider（`source_provider`）与目标默认 provider 配对判断，不依赖扫描的 `provider_mismatch` 标记；任务中心的源 provider、公开 `TaskSummary` 当前 `modelProvider`/`model` 展示、provider 筛选与「更改提供商」入队的源判定同用上述解析后的当前有效值。「更改提供商」的“已是目标”跳过仅在有效值与原始 DB 缓存证据均等于目标提供商/模型时生效；任一不一致则正常入队交执行前复核如实处理，不以 DB 空值拒绝已可识别的源 provider。纯提供商问题本身不是离线修复项，不会单独进入「修复所选」入队。

扫描范围由修复页手动触发（按项目筛选或全量扫描），仅读取所选任务的详细问题。
`config.toml` 中选定的配置档优先于顶层设置，合法模型集合来自显式指定的目录和默认模型。

### 2.5a 超大图片条目瘦身（请求出口）

`view_image` 工具把图片以 base64 data URL 写进 `function_call_output.output`
（`[{"type":"input_image","image_url":"data:image/png;base64,..."}]`）。
官方移除响应存储后 Codex 每次请求全量回放历史，图片积累导致请求体超过上游
nginx 体积限制（Kimi 实测 `413 Payload Too Large`，阈值约 100 MB）。

**处理规则**（只在上游兼容改写之后触发）：

- 请求体超过阈值（`image_slim_threshold_mb`，默认 15 MB，base64 口径，0=禁用）时触发；入站原始请求体字节数未超阈值时 O(1) 快速短路，避免无谓序列化扫描；
- 收集所有含 `input_image` 的 `function_call_output` 条目，按位置（=时间顺序）排序；
- 保留最近 `image_slim_keep_recent` 张（默认 5）不动；
- 从最旧开始，把 `input_image` 替换为 `input_text` 占位文本（含原始大小与 call_id），
  直到请求体低于阈值；
- 占位文本保留「这里看过一张图」的语义与调用信息，不携带像素；
- 用户主动贴入的 `message` 图片不受影响（只处理工具输出）。

日志与 `/health` 计数：`img_slim` / `images_slimmed`。

**离线侧（独立专项「图片瘦身」）**：统一扫描与瘦身共用同一字节门槛（单行 > 64 KB）
与默认保留最近 5 张策略（`image_slim_keep_recent`），在任务中心以中性徽标（`图片瘦身 ×N`）
与 `has_images` 筛选呈现，不计入 `可修复` 或 `has_issues()`，也不随「修复所选」或模型修复解压后
隐式触发。仅当用户在任务中心显式勾选并确认「图片瘦身」时才入队执行——改写 rollout 把旧
`input_image` 替换为占位文本，改前备份并联动血缘回填（直接复用瘦身阶段产出的回填与错误，不重复
执行血缘修复）。离线瘦身需要 Codex 未运行（与其它静态修复同窗口约束）。

离线图片瘦身支持**按页预览与逐图选择**（`list_thread_images` / `enqueue_image_slim_selection`）：

- 预览只读扫描线程相关分片（`function_call_output` 中的 `input_image` 图片，`.jsonl` 与 `.jsonl.zst` 均可预览），
  按 `shard_ref`（分片文件名哈希短码）+ 物理行号 + `output` 下标生成不含本机路径的稳定 opaque `imageId`；
  分页默认 `pageSize=12`、最大 `24`，顺序稳定，游标为偏移量字符串；返回 `sourceFingerprint`（全部相关分片
  文件名与原始字节 SHA-256 汇总哈希），任何分片变化都会改变指纹。
- 缩略图在 Rust 本地生成，只对当前分页的图片做 base64 与图像解码，统一缩放至最长边约 256px 的 JPEG
  data URL（单张字符串 < 64 KB），不返回原图 base64；`width / height / mime / byteSize` 来自原图，
  无法解码的图片给占位缩略图与空尺寸。日志与导出不含图片内容。
- 默认动作复用现有规则：超过 64 KB 行阈值的图片中保留最后 `5` 张（默认 `keep`），其余默认 `slim`，
  未达阈值图片默认 `keep`。`.zst` 分片内图片项 `writable=false`，只要存在 `.zst` 分片或任务归档/审查/
  无图片则报告 `writable=false`。
- 选择入队为稀疏 `overrides`（仅允许 `slim` / `keep`）：后端重新扫描并重算默认动作，校验 `sourceFingerprint`
  一致、全部 `imageId` 合法且不重复、明文 `.jsonl` 可写；任一不一致返回错误且 fail closed 不写队列。
  最终选中的 slim 图片集合与源指纹持久化在队列文件 `imageSlimSelections` 中（不在队列项与历史里存图片内容）；
  未选择任何 slim 图片返回 `enqueued=0` 及 `skipped` 原因且不写队列，重复提交相同选择幂等返回 `enqueued=0`。
  同任务已有普通非显式待执行项（非迁移、无显式目标、非工作目录修复且非待副本验收）时，图片选择并入该项
  `kinds.images`，不另建同 `threadId` 并行队列项；已有待副本验收项时跳过并返回原因。
- 执行沿用队列执行窗口（Codex 完全退出后才执行，逐项前复检进程）并在改写前再次核对指纹；只替换选中的
  `input_image` 部分为既有占位文本（同一行未选中的图片原样保留），改前建 `.bak-slim` 备份、联动直接子分片
  `history_base` 偏移回填，实际改动后重置该线程分页历史投影（历史库先一致性备份）。无实际改动时不重置投影。

**投影重置（仅在发生实际改动时触发）**：仅当图片瘦身实际替换了图片或血缘回填实际更新了偏移后，
执行器才清除该线程全部身份（主 tid + 各分片 ref id）在 `thread_history_1.sqlite` 中的派生投影
（items / turns / realtime / 游标，历史库先做一致性快照备份）；若扫描后无需改写则不创建投影备份、不重置投影。
### 2.6 模型修复自动化的触发设计

触发源只看 `~/.codex/config.toml` 的 **mtime + size 指纹**，不监控
`cc-switch-model-catalog.json` 作为触发，也不和 CCS 捆绑。无论配置由 CCS、用户手改还是
脚本写入，只要 `config.toml` 变化，就重新计算目标模型与合法集合。

- 目标模型：`config.toml` 的 `model`；
- 合法集合：读取 `config.toml` 中 `model_catalog_json` 引用的文件（这是 Codex 配置引用的
  文件，不是 CCS 专属概念）；文件存在则使用其 slug 集合并包含默认模型；
- 目录文件缺失、不可解析或为空：不得报错、不得停用，合法集合回退为
  `{config.toml model}` 单元素，即「与默认模型不同就修」；
- 后续如需给手动配置用户更多控制，可在 Halcyon 自己的 config 中增加可选
  `model_repair.allowed_models` 覆盖项。

唯一硬约束是**修复必须发生在 Codex 完全退出期间**。本机实测：任务一旦在 Codex 中打开，
rollout 立即变为可读不可写；空闲、turn 结束、API 归档都不释放，直到 App 退出。App 启动时
还会缓存任务设置，启动后再修文件，打开任务仍会用缓存旧模型写回。SessionStart hook 的输入
虽含 `model` 与 `transcript_path`，但触发时文件已锁，只能检测/提示，不能写；hook 与
“看护脚本监听 Codex 退出”路线均已放弃。

推荐顺序：

1. 完全退出 Codex；
2. 切换 / 手工修改 `config.toml`；
3. Halcyon 检测到 `config.toml` 指纹变化后修复全部可写任务；
4. 启动 Codex 并打开旧任务。

若用户未退出 Codex 就切换配置，不执行修复（避免与 Codex 抢锁）；
待下一次 Codex 完全退出窗口统一补修。

写入安全：修复前「探测锁 → 备份 → 追加 → 行数/指纹复核」，被锁或指纹变化的
文件一律跳过并保留现场，不得强行写。

## 3. 请求处理流程

```
接收 /v1/responses（body.model = hcy-<entry_key>/<real_model>）
  ├─ 校验 JSON 对象与 hcy-<entry_key>/<real_model> → 不合法 / 缺失返回 400
  ├─ 精确匹配入口与已登记模型 → 未知 / 停用 / 未登记返回 404
  ├─ 读取 SecretsStore 托管 API Key → 缺失返回 401（绝不透传入站凭据）
  ├─ 逐条检查 input[]：
  │    ├─ 孤儿注入条目 → 改写成 user 消息
  │    ├─ agent_message → 改写成等价 assistant 消息
  │    ├─ 旧形状 web_search_call → normalize / drop
  │    ├─ 空工具名 function_call（及可归属输出）→ user 说明消息（原文保留）
  │    ├─ 工具回合夹层 / 缺 output → 重排或补 aborted
  │    ├─ 空文本消息（全部文本 part 为空串）→ 丢弃；混合内容 / 工具输出中的空文本分片 → 剔除
  │    └─ 其余条目 → 原样保留（含正常配对的 function_call / function_call_output）
  ├─ 还原 body.model = <real_model> 并记录脱敏改写摘要
  └─ 剥离入站凭据、注入托管 Key，转发到 entry.upstream + 相对路径（去重 /v1）；响应（含 SSE 流）逐块回传
```

约束：

- **纯聚合路由与凭据隔离**：服务端仅保留 `GET /health`、`GET /v1/models` 与聚合转发入口；
  入站 `Authorization`、`ChatGPT-Account-Id`、`X-Api-Key`、`Api-Key` 一律剥离，绝不透传或落盘；
- 判定「孤儿注入条目」必须同时满足：`type == function_call_output`、缺 `call_id`、且有 `name` 或 `namespace`
  —— 正常配对输出绝不改写；
- 工具回合修复只搬移 output 的位置或补协议必需的空结果；不改 arguments、不改正文、
  不在正常的连续并行调用中插入额外条目；
- 任何解析异常都退化为「原样透传 + 记日志」，避免垫片自己变成故障点。

## 4. 启动与生命周期

- 代理是常驻进程，不随 Codex 退出而停止；
- `ensure` 子命令：探测 `http://127.0.0.1:8788/health`，不通则以 detached / 无窗口方式拉起，
  等健康后静默退出（幂等，可供 `SessionStart` hook 反复调用）；
- `/health` 返回版本、路由数量、已改写计数，便于人工确认。

### 4.1 开机启动归属（Windows 单链接策略）

Windows 的开机启动 = 用户启动文件夹里的一条快捷方式 `…\Startup\Codex Switch.lnk`
（带 `--autostart`、工作目录为 exe 所在目录）；`StartupApproved\StartupFolder`
里的同名值 `0x02…` 表示「已启用」。

一台机器上可能同时存在两份 Codex Switch（安装版 `%LOCALAPPDATA%\CodexSwitch\cx-switch.exe`
与便携版 `app\cx-switch.exe`），它们**共用同一条链接名**。只按「链接是否存在」判断会互相抢：谁启动谁把它改写到自己的 exe 上。所以归属判定必须带上「链接目标是不是本份」。启动时会安全迁移/清理指向本程序（当前 `cx-switch.exe` 或同目录旧 `halcyon.exe`）的旧 `Halcyon.lnk`，绝不误删第三方快捷方式。

现策略（方案 B）：**链接名不变，判定带上归属**。

| 链接状态 | 是否算「本份已启用」 | `reconcile()` 动作 |
|---|---|---|
| 链接不存在、无旧 Run 项 | 否 | 什么都不做 |
| 链接目标 == 本 exe | 是 | 重建（自愈：目录搬迁 / 改名 / 参数变化） |
| 链接目标 != 本 exe | 否（托盘显示「由另一份安装持有」） | **不动它** |
| 只有旧版 Run 项 | 是（迁移意图） | 建链接，然后清理 Run 项 |

用户显式点「开机启动」时的动作：

- 当前未启用（含「被另一份持有」）→ **接管**：覆盖链接指向本 exe，重置审批值为 `0x02`；
- 当前是本份 → 关闭：删链接 + 删同名审批值；
- 当前由另一份持有且要求关闭 → 什么都不做（不替别人关）。

比较目标路径时忽略大小写、首尾引号与 `/`、`\` 差异，同一路径的不同写法不算「别人」。
判定全部落在 core 的纯逻辑 `halcyon-core::autostart`（可单测）；
app 侧只做 PowerShell 读写，不再自带判定分支。

## 5. 非目标

- 不做协议转换（Responses 与 Chat Completions 互转）——那是 CC Switch 之类工具的职责；
- 不改写模型产生的正常工具调用链路；
- 不替代客户端修复：上游修好后把 `base_url` 改回即可，本项目可直接停用。

## 6. 来源标注与回复语义（A+）

改写后的 user 消息形状：

```
[跨任务消息 · via=<name> · namespace=<ns> · source_thread=<id> · link=codex://threads/<id>]

<正文，逐字保留；`<codex_delegation>` 信封原样在内>
```

设计取舍：

- **保留正文 + 一行标注**，不试图伪造 `function_call` / `function_call_output` 配对——
  那会把"不是模型发出的调用"写进历史；
- 标注让接收方仍能回答"谁发来的、要不要回复、回到哪个任务"，而不必依赖平台提供的元数据
  （平台元数据在改写后就丢了）；
- 标注可关（`orphan_header = false`）；关掉后只剩正文，接收方**看不出**这是跨任务消息。

跨任务投递本身是**单向**的：发送方只收到 ack（目标线程 id），不会有自动回环。
需要回执时，由发送方在自己的提示里写清楚"完成后回哪个线程"。

## 7. 投递模式矩阵（代理不参与调度）

| 投递模式 | 接收方空闲 | 接收方正在跑 | 垫片的作用 |
| --- | --- | --- | --- |
| `queue` | 直接进上下文 | 排队，当前轮结束后进上下文 | 进上下文的那条历史条目被改写成 user 消息 |
| `steer` | 直接进上下文 | 打断当前轮并转向 | 同上，不改变打断时机 |
| `interrupt` | 直接进上下文 | 中断当前轮 | 同上 |

垫片只改"报文长什么样"，从来不决定"什么时候投递"。

## 8. 能力边界与三类契约

- 上游必须**实现了 Responses 协议**：代理只做形状修正，不做协议转换；
- 只能修**请求出口**能看到的东西：需要用户干预的会话级状态（例如客户端内存态缓存）不在此列；
- 代理是关键路径：它没跑而 `base_url` 又指向它，请求会连接失败——因此用 `SessionStart` hook 兜住；
- 未知形状一律"原样透传 + 记日志"，不猜、不拦。
- **聚合接入与头隔离**：Codex Switch 作为本地提供商集成商，默认不改写用户 `~/.codex/config.toml`；用户在 Codex 中按面板提供的接入参数（名称 `Codex Switch`、Provider ID `halcyon`、基础 URL `http://<host:port>/v1`、身份验证「无」）自行添加并切换 `OpenAI` / `Codex Switch`。`GET /v1/models`（忽略 `client_version` 等查询参数）直接返回 Codex 目录格式 `{ "models": [...] }`（仅含启用入口，按 `entry_order` 分配 `priority`，零凭据）；命中 `hcy-*` 转发第三方时强制替换 `Authorization` 并剥离 `chatgpt-account-id` / `x-api-key` / `api-key`；访问与拒收日志仅记录脱敏后的元信息（不含正文与凭据）。保留「仅生成模型目录文件」作为可选兜底（不改写 `config.toml`），保留官方 `auth.json`。
- **已知限制**：`multi_agent_v2` 跨提供商子 agent 加密任务不可解密；切换提供商后，此类子任务需在原提供商完成或重新发起（仅提示，不在引擎层拦截）。

| 契约类别 | 处理时机 | 允许修改范围 | 典型能力 |
|---|---|---|---|
| **仅实时改写** | 请求出口 | 仅当次出站 HTTP 请求体（不落盘、不改 rollout） | 孤儿注入、`agent_message`、旧 `web_search`、空工具名 `function_call`、工具回合异常、空文本/空 reasoning、多图工具结果策略、请求体超大图片瘦身 |
| **离线仅追加 / 元数据** | Codex 退出期间 | `state_5.sqlite` 索引、活动分片 append-only 权威记录、writable roots 重定向/移除（改前一致快照与备份） | 模型切换修复、`openai ↔ halcyon` 任务迁移、目录失效修复 |
| **离线图片瘦身与偏移回填** | 独立显式专项 / 血缘修复 | 旧图片 base64 替换（须经独立确认，不随「修复所选」隐式触发）、联动子分片血缘字节偏移回填、重置分页历史投影游标（改前带时间戳备份） | 大体积历史图片专项瘦身、血缘断链偏移校准、投影库重置 |

## 9. 余额/额度查询（声明式规则引擎）

托盘与面板的用量数据来自各提供商的余额/额度接口。解析走**统一声明式规则引擎**
（`balance::parse_custom`）：内置三家提供商模板只是内置 `CustomSpec` 等价物，
与用户自配的 `template = "custom"` 走**同一条解析路径**，不存在两套逻辑。

路由配置：

```json
"balance": {
  "template": "deepseek | kimi | glm | custom | none",
  "url": "查询地址（custom 必填；其余场景为覆盖内置地址）",
  "custom": { "sources": [ ... ], "scale": 100, "label_map": { ... } }
}
```

- 不写 `balance`：按上游 host 自动识别（deepseek / kimi / glm）；
- `template = "custom"`：用户声明式规则生效，接新提供商**零开发**（设置页
  每条路由的「用量查询」按钮 → 对话框配置 + 即时测试）；
- `template = "none"`：关闭该路由的查询。

规则要点（字段路径语法 `a.b[0].c`，`|` 候选回退，`/` 开头取响应根）：

- `sources[]`：行来源（数组 / `rows_as=map` 键→条目 / 单对象），多来源合并；
- 行字段：`label`（`@key` / `str:字面量` / 路径）、`pct`、`used`、`limit`、
  `remaining`、`reset`、`detail`（插值模板 `{path}` / `{path:默认}` / `{{` 转义）；
- pct 优先级：**pct 直读（×scale，四舍五入）→ used+limit → remaining+limit**；
- `label_map` / `label_strip_prefix`：档位名映射与去前缀（先映射后剥前缀）；
- `field_map`：detail 占位值替换，`"*"` 通配项里 `{raw}` 引用原值；
- `flag_suffix`：条件追加后缀（如 `is_available=false` → `（不可用）`）；
- `row_filter` / `row_overrides` / `sort`：行过滤（`one_of` 非空时做白名单，`none_of` 做排除列表，
  两者至少一个非空；`path` 支持 `@key` 取 map 键名）、map 按键覆盖、分组稳定排序；
- detail 任一占位缺失且无缺省 → **整个 detail 丢弃**（不字面输出）；
- 行的保留条件：`pct` 或 `detail` 至少其一；全部来源提取不到行 → 解析失败
  （面板显示"解析失败"+原始数据仍可见，不崩溃、不显假零）。

内置 GLM/Zhipu 模板语义：响应行为
`{ code, data: { limits } }`；`TOKENS_LIMIT unit=3 number=5` 是 5 小时窗口，
`TOKENS_LIMIT unit=6 number=1` 是周窗口，`TIME_LIMIT unit=5 number=1` 是
MCP 月度工具额度（detail 取 `currentValue/usage`，如 `0/4000`）。

内置 Kimi 模板语义：只展示 5 小时（`5h 额度`）、月总额度、月编程额度等剩余窗口及各自重置时间，
不生成周额度 / `7d` 行——忽略根级 `usage` 周计数与 `usages.limit_7d`（即使历史响应仍带这些字段）。
双形态合并保留 5h 去重：根级 `limits[].detail` 的 5h 真实计数优先，`usages` 仅补缺并按标签去重；
排序保持 `5h → 月总额度 → 月编程额度 → 其他月窗口`。若响应只含周窗口则按解析失败处理（不显示空白或
0% 假行）。界面与托盘直接渲染统一 `QuotaRow` 列表，不做前端过滤。

安全边界不变：规则只接触**响应体**；查询仅使用 `SecretsStore` 受控托管的 API Key，
不落盘、不进日志、不回显界面；未配置 Key 时提示先为入口保存 API Key，不发网络请求。

配置校验：`template=custom` 缺 `url` / 缺 `custom` / 规则不合法（空 sources、
路径或模板语法错误、空 sort 规则等）在配置加载与保存时即拒绝。

## 10. 运行数据目录分离（Velopack 前置）

Windows 按四级判定：

```
1. --data-dir <path>       命令行参数（最高优先级）
2. HALCYON_DATA_DIR        环境变量
3. exe 旁 data\ 目录存在   portable 模式
4. %APPDATA%\CodexSwitch   安装版默认
```

macOS 不走此判定，维持 `~/Library/Application Support/CodexSwitch/`。

### legacy 迁移

现有便携用户的 `app\` 目录里只有 `config.json`、没有 `data\`。严格按四级
判定会命中第 4 级 `%APPDATA%\Halcyon`，导致配置"消失"。迁移规则：

- resolve 结果不是 exe 旁 `data\` + exe 旁存在旧版 `config.json`
  + 目标 `data\config.json` 不存在 → 创建 `data\`、复制旧 config 进去
- `data\config.json` 已存在 → 绝不覆盖（幂等）
- 旧 `config.json` 原样保留（天然备份）

`config::default_config_path()` 改为 `<data_dir>/config.json`。
## 11. Velopack 打包与启动钩子

### 启动钩子

`app_lib::run()` 入口最前调用 `VelopackApp::build().run()`。这处理
`--veloapp-*` 生命周期参数（install / uninstall / update / obsolete 等），
安装器握手完成后即退出对应子进程。非 Velopack 环境（portable `app\`、
dev `target\`）下完全 no-op，不影响正常运行。

### 打包（一次构建、多通道共用）

统一构建目录 `target\release-package`，带
`RUSTFLAGS=-C link-arg=/Brepro`（MSVC 确定性输出 → 可复现）。

`scripts/build-velopack.ps1`：

1. 版本一致性检查
2. 安装/更新 vpk CLI（`dotnet tool update -g vpk`）
3. **一次构建**：`npm --prefix ui run build` +
   `cargo build --release -p halcyon-app --features custom-protocol`（`CARGO_TARGET_DIR=target\release-package`）
4. stage（cx-switch.exe + LICENSE + VERSION + README）
5. `vpk pack`（packId=CodexSwitch、mainExe=cx-switch.exe、icon=icon.ico、shortcuts=StartMenuRoot；
   `--splashImage` + `--splashProgressColor #F4622F` 为硬要求，缺图直接报错）
6. `build-portable.ps1 -FromBuild target\release-package\release`：**复用同一份产物**打
   portable zip，覆盖 vpk 默认的 `*-win-Portable.zip`
7. 输出到 `dist\velopack\`（含 Setup.exe）

### 双轨产物

- `build-portable.ps1` → portable zip（`data\` 标记目录）；独立运行时自己构建，
  给 `-FromBuild <dir>` 时只打包
- `build-velopack.ps1` → Velopack Setup.exe + nupkg（安装到 `%LOCALAPPDATA%\CodexSwitch\`）

两个通道共用同一次构建，所以 nupkg/Setup 与 portable zip 里的 `cx-switch.exe`
逐字节相同（两个通道共用同一次构建）。
## 12. 安装版更新通道（Velopack）

安装版的应用内更新走 Velopack `UpdateManager` + `HttpSource`；portable 走
自研 minisign 清单 + helper/journal 链。运行形态按 §10 判定。两条通道都是
**零 API**：不触碰 api.github.com，全部读取走 `releases/latest/download`
CDN 路由（见 §12.3）。

### 分流

```
check_update / update_download / update_install
  ├─ Velopack locator 存在且非 portable → Installed：Velopack check/download/apply
  └─ 其余（我们的 app\ portable、dev target\）→ 自研链（不变）
```

`UpdateManager::new(NoneSource, ..)` 成功即 locator 存在；`get_is_portable()`
区分安装版与 Velopack portable。

### 授权

无需授权：公开仓的 `releases/latest/download` 路由匿名可读，且不是
api.github.com——不占匿名 API 限额（60 次/小时/IP），无需任何凭据，
应用不保存任何 GitHub 令牌。
### 错误分类

Velopack 错误映射为 `VelopackErrorKind`（NotInstalled / Network / Checksum /
Size / Package / Unsupported / Internal）与 `retryable`，供 UI 展示。
### 12.1 安装器参数与 portable 覆盖

`build-velopack.ps1` 传给 `vpk pack` 的参数：`--packId CodexSwitch`、
`--packTitle "Codex Switch"`、`--packAuthors weyham`、`--mainExe cx-switch.exe`、
`--icon src-tauri\icons\icon.ico`、`--shortcuts StartMenuRoot`；
`--splashImage packaging\velopack\splash.png` 与
`--splashProgressColor #F4622F`（品牌橙，深色底对比度足够）为硬要求：splash 缺失时
直接报错中止，提示先跑 `packaging/velopack/make-splash.py`。

### 12.2 预发布（Pre-release）不可见

零 API 源只读 Latest Release（GitHub 的 Latest 指针从不指向 pre-release），
两条通道都看不到 Pre-release，也没有运行时开关。联调「已装版本 → 预发布版本」
改为直接安装对应包。
### 12.3 双通道的零 API 读取与失败可见性

两条通道读的都是 Latest Release 的 CDN 资产，不调用 api.github.com：

| 通道 | 取版本的方式 | 下载制品的方式 |
|---|---|---|
| 安装版（Velopack `HttpSource`） | `releases/latest/download/releases.win.json` | 包文件名相对拼接到同一路由 |
| 便携版（自研 minisign 链） | `releases/latest/download/latest.json`（+`.minisig`），清单自带版本号与制品 `url` | 清单里每个平台的 `url`（`releases/download/<tag>/<资产名>`） |

清单平台条目同时保留 `assetId` 字段：只服务于 1.0.0 旧客户端的 API 路径，
新客户端不再使用。`latest.json` 或 `latest.json.minisig` 缺失时自研链报
`InvalidManifest`——是**报错**，不是「已是最新」。清单未包含本平台键
（该平台本次未发布）时按「无更新」处理，不报错。

两条通道都不携带任何凭据，应用不保存 GitHub 令牌。安装版 check / download /
apply 三个入口都是 async，不阻塞 UI 线程。

失败可见性：`set_velopack_error()` 会 `log::warn!` 记录错误分类与原始 message；
`app_info_from_update()` 在 `UpdatePhase::Error` 时把 `view.error.message` 拼进
`update_note`，所以关于页「检查失败」徽标旁就能看到原因。
### 12.4 检查阶段与安装阶段的版本语义

两条语义刻意分开：

| 阶段 | 函数 | 清单版本 < 本地版本 |
|---|---|---|
| 检查（有没有更新） | `compare_versions()` → `VersionOrder` | **`LocalNewer` → 已是最新**（附一条 info 日志） |
| 安装（能不能装） | `ensure_not_downgrade()` | `DowngradeRejected`（保留降级保护） |

检查阶段只回答「有没有更新」，刻意不复用安装阶段的 `evaluate_candidate_version()`：复用会把「清单比本地旧」变成 `DowngradeRejected` → 面板「检查失败」；而清单源停在旧版本（`latest.json` 没跟着升）时，每次检查都会误报。`RemoteNewer` 才算有更新。

**降级语义**：任何构建下检查阶段都不提供降级包（`RemoteNewer` 才算有更新）；**降级联调改为直接安装旧版 Setup**；安装阶段的
`ensure_not_downgrade()` 保护未变，`artifact.allow_downgrade` 字段仍会被解析，
只是不再影响检查阶段。

### 12.5 特殊验收发布的注意事项

1. Latest 归属决定客户端看到什么：`releases/latest/download/latest.json` 跟随
   GitHub 的「Latest」指针；Latest 指向的 release 版本若低于本地，检查更新稳定
   返回「已是最新」，不会误升级、也不会报错；
2. 不是给更新链用的 release 不要放 `latest.json` / `latest.json.minisig`：
   这两个文件由离线私钥（minisign）签名，一旦存在就会进入升级链路。
`vpk pack` 后，用 `build-portable.ps1` 自产 portable zip 覆盖
`dist\velopack\CodexSwitch-win-Portable.zip`（保持 vpk 文件名），并校验 zip 含
`data/` 条目。原因：vpk 默认 portable（`.portable` + `current\`）没有 `data\`
标记、真程序在 `current\` 下，不符合我们的便携行为。

## 13. 修复记录与队列不变量

- **队列只放待执行项**。执行结果（成功 / 失败及原因）在结算时逐条写进
  `repair-history.jsonl`，随后从队列移除；加载时自动清理非 Pending 条目。
  因此「队列」= 待办清单，「记录」= 结果台账，两处职责不重叠。
- **取消 = 从队列移除**（「本轮跳过」）。不再保留 Cancelled 状态。
- **批次结算事件携带实际 `kinds`**：批处理结果 `items[]`（`BatchRepairEntry`）在结算时逐项写入当前结算项的 `kinds`（`{ model, migration, cwd, roots, lineage, images }` 布尔集合，camelCase JSON），原有 `threadId`/`title`/`project`/`outcome`/`details` 字段与 `outcome` 取值不变；同一 `threadId` 多个实际结算项逐条各自携带，不按 tid 去重覆盖。
- **批次队列合并按原项身份配对与分门结算**：队列项内 `images`（含联动血缘）/`roots`/`lineage`/`cwd`/`migration` 每类执行成功后立即清除该项待执行 `kinds` 位并消费 `imageSlimSelections`；暂停或 `RetryLater` 项保持 `Pending`（仅留未完成 `kinds` 位与剩余重试时间；`RetryLater` 立即落盘只写过滤后的待执行克隆快照，绝不缩短迭代中的内存队列长度），不写完成历史与批结果事件。`model` 实际完成后才清 `model` 位并结算；仅成功（`done`）历史与 `BatchRepairEntry.kinds` 记本次实际完成 `kinds`，失败/跳过保留本次请求 `kinds`。进度回调仅在共享队列能唯一精确匹配原快照项时移除该项；批次结束合并先按精确身份（`kinds` 相等）一一配对，未精确匹配项再按合法 `kinds` 收缩子集做互唯一 1:1 配对，子集匹配有歧义时保守保留当前队列原项与选择，采用 worker 剩余项时合并后不含已成功分类，随后按队列中剩余 `Pending` 图片项修剪选择。
- **同一线程只有一行**：模型再次变化时，Failed/Done 的条目原地复活为待执行，
  而不是追加新行（否则队列卡会出现「已完成/失败」残留行 + 新待执行行并存）。
- 「修复记录」页支持搜索、单条删除、清空；删除按「最新在前」的展示下标定位，
  写回时恢复文件顺序（临时文件 + rename，避免半写）。
- 队列项只存身份（thread id + 修复类型）与入队时的展示名；**读取与写记录时都用展示索引
  实时解析项目名/标题**（用户之后改项目归属、或修了名字解析，旧值不会固化）。

## 14. 自动修复进度卡片（任务栏上方）

托盘 tooltip 的「x/N」不显眼（用户反馈），因此执行期间额外显示一个独立无边框窗口
（`repair-progress`，360×86，无焦点、不进任务栏、贴主屏工作区右下角）：

- 阶段一（扫描，30-40 秒，总量未知）：不确定进度光带 + 「默认模型已切换为 <模型>」；
- 阶段二（执行）：`settled / total` 确定进度 + 副标题显示刚处理完的任务与结果；
- 收尾：显示「自动修复完成 · 成功 N 个」并停留 5 秒后自动隐藏；
- 隐藏用代际计数（`PROGRESS_GEN`）作废旧的「到点隐藏」任务，避免新一轮开始时卡片闪没。

托盘图标：红 = 未运行，黄 = 无流量，绿 = 有流量（闪烁），蓝点 = 自动修复中。

## 15. 便携日志目录与跨平台路径解析

- **便携版日志固定写 `exe\data\logs`**，不再用 Tauri 的 `app_log_dir()`：后者取决于
  「谁启动了进程」的用户环境，从 Codex 应用容器（MSIX）内启动时会被重定向到容器视图，
  同一台机器出现两份互不可见的 `halcyon.log`，排障时表现为「日志忽然停了」。
  安装版仍用系统日志目录。
- **项目归属展示**：任务中心与修复记录共用项目分组。明确的项目归属优先读取
  `.codex-global-state.sqlite` 的 `thread-project-assignments`，`state_5.sqlite` 的
  `project_id → projects.name` 作为补充；子代理仅在父任务有明确项目时继承，
  并标记“继承自父任务”。没有明确归属的任务统一放入「未归属项目」并置底，
  `cwd` 仅用于详情展示，不再用于推断项目身份。项目带显示任务数与待修复数，
  项目全选框位于项目名前，任务行使用一级缩进；折叠状态仅保留在当前面板会话，
  历史记录按当前有效归属重新展示，不回写历史文件。
- **历史备份安全清理**：仅扫描并管理 Codex Switch 自身生成的 6 类白名单备份（`state_5.sqlite.bak-migration-*`、`thread_history_1.sqlite.bak-projection-*`、`.codex-global-state.sqlite.bak-halcyon-*`、`sessions`/`archived_sessions` 下的 `*.bak-migration-*`、`*.bak-slim-*`、`*.bak-lineage-*`，以及 `<data_dir>/deleted-backups/<YYYYMMDD>-<HHMMSS>-<thread_id>/` 任务删前备份目录），不触碰外部备份、嵌套子目录与符号链接。支持按原文件保留最近 N 份（`0` 为全部清理）与清理早于 N 天的备份，删除前服务端重新扫描校验且在自动修复执行中或存在未完成迁移标记时 fail closed；修复页提供策略预览与不可恢复二次确认。
- **任务修复为按需工具**：由用户在修复页手动扫描并勾选入队；加载持久化队列时丢弃非手动（`automatic: true`）条目并立即落盘。手动入队与执行前校验提供商与模型前缀一致性（`halcyon` 仅允许 `hcy-*`，非 `halcyon` 禁止 `hcy-*`），不匹配时跳过并清理待执行的模型/迁移项（保留独立修复项）。

## 16. Codex 兼容自检

- 纯只读、零网络、零外部进程启动，涵盖 5 项本地结构检查：
  1. `sqlite_schema`：探测未知新版本主库（如 `state_6.sqlite+`、`thread_history_2.sqlite+`），核查 `state_5.sqlite` 关键列与 `thread_history_1.sqlite` 投影游标列；
  2. `global_state`：检查全局状态库/JSON 预期键及未知新全局状态库；
  3. `rollout_format`：有界扫描 `sessions` 扩展名与索引路径可解析率；
  4. `integration_config`：核查 `config.toml` 中 `[model_providers.halcyon]` 登记状态与 `/v1` 规范、模型目录可读性（若已设置）与 `auth.json`（已登记但当前选用官方/默认提供商视为正常；未登记或未接入不计入结构漂移）；
  5. `record_schema_sample`：采样最近活跃分片（`.jsonl` / `.jsonl.zst`，跳过自动审查分片），检测未知顶层记录类型、未知结构复杂检查点（与迁移校验复用同一规则）及新增检查点字段。
- 调度与提示：应用启动 15 秒后首检，之后每 30 分钟仅在距上次检查满 24 小时或检测到 Codex 版本号变化时重检；仅在存在结构漂移（`drift_count > 0`）时于托盘 tooltip 与修复页顶部显示克制提示。
- 脱敏边界：`redacted_summary` 仅含版本、检查时间、整体状态、漂移数及各项状态与摘要，不包含本机绝对路径、用户名、线程 ID、对话正文或凭据。

## 17. 工作目录修复与模型元数据

- **独立工作目录修复**：只有 `cwdExists = false` 的任务可使用该门类，
  不放在「更改提供商」流程中。用户选择已经存在的目标目录后进入修复队列，
  不自动创建目录，不更改模型、提供商或项目归属；正常项目任务不显示该入口。
- **推理档位编辑**：模型编辑器支持逐模型选择 `none / minimal / low / medium / high /
  xhigh / max / ultra` 及默认档位，也支持将同一设置批量应用到本入口全部模型。
  档位按固定顺序去重保存，未知值拒绝；默认档位未显式指定或不支持时优先 `high`，
  不支持 `high` 时取最高已声明档位。仅声明 `none` 表示关闭思考，
  空选择表示沿用默认而不是关闭思考。`persistent` 仅保留在已有配置中，不作为可选档位。
- **模型元数据补全**：拉取上游模型时可使用 `models.dev` 只补全新模型的空字段，
  带 TTL 缓存与网络失败 stale 回退，不覆盖上游或用户已有值，不发送 API Key、
  Provider URL 或对话内容。元数据目录不可用时不阻断模型列表拉取并允许手动编辑。
  `contextWindow / supportedReasoningLevels / inputModalities` 与本地 `EntryModel` 字段对应，
  上游 `/v1/models` 与本地配置共用同一事实源，不要求 `model_catalog_json`。

## 18. 子代理迁移副本验收

- **入口与契约**：`validate_subagent_migration` IPC 接收 `{ threadId, targetProvider, targetModel }`，
  返回 camelCase 报告（`threadId / targetProvider / targetModel / status / canApprove /
  originalUnchanged / startedAt / finishedAt / steps`）。参数为空或格式非法、目标模型前缀与提供商
  不兼容、已有另一场验收或正式修复执行中、源索引无法只读定位时返回 `Err`；验收未通过本身返回
  `status = "failed"` 的报告。`canApprove = true` 当且仅当 `status = "passed"` 且 `originalUnchanged = true`，
  验收本身不调用放行接口，放行仍由用户确认后单独触发。
- **固定六步判定**：`snapshot → preflight → migrate → resume → turn → original` 六步恒按顺序齐全；
  任一必须步骤 `failed` 或因前序失败而 `skipped`，整体即为 `failed` 且 `canApprove = false`。
- **隔离快照**：在系统临时目录创建独立 `CODEX_HOME`，只读打开源 `state_5.sqlite` 并用 SQLite 在线
  备份导出一致性快照（含全局状态库快照），复制活动分片及沿 `history_base` 回溯的完整祖先分片
  （覆盖 `sessions` 与 `archived_sessions`；重复引用、真缺失、成环或路径越界一律 fail closed），
  隔离库内重写目标 `rollout_path` 并删除无关任务行。隔离 `config.toml` 绑定入参指定的目标
  `model_provider` / `model`（不静默改用全局默认），移除 `profile` 选择器与 `mcp_servers` / `hooks`
  配置段，并通过 `app-server --disable` 关闭插件、远端插件、市场预取、`apps` 与工具推荐，避免后台
  外网市场拉取和残留子进程锁目录。`auth.json` 仅在临时目录内字节复制并收敛权限，内容不进入内存日志。
- **真实预检、迁移与官方续跑**：在隔离副本上执行现有迁移预检、目标迁移计划校验与本地迁移，并确认
  无残留 pending 标记；随后在显式注入 `CODEX_HOME` 的独立 `codex app-server` 进程上执行官方
  `thread/resume`（核对返回的任务、提供商、模型与目标一致）并发送不含用户正文的固定最小测试 turn，
  必须收到对应 `turn/completed` 且 `status = "completed"`。官方拒绝 multi-agent v2 子代理直接
  resume 或 turn 时如实判 `failed` 不放行。测试 turn 会把副本上下文发送到目标上游。Codex 桌面正在
  运行不妨碍隔离验收（不调用桌面进程探测中止），但验收与正式修复队列共用同一执行闸门互斥，
  进程内同一时间只允许一场验收。
- **原任务完整性**：验收前后对原任务相关 rollout 分片及 `state_5.sqlite` 计算 SHA-256 指纹并比较；
  验收期间若外部 Codex 改动了原任务文件，则 `original` 步骤 `failed`、`originalUnchanged = false`、
  整体 `failed` 并提示重新验收，不宣称原任务未变。
- **清理与脱敏**：临时目录无论成功失败均在关闭隔离 app-server 后带退避重试清理，报告不返回临时路径；
  步骤 `detail` 仅为固定说明或经路径与凭据样式 token 脱敏并截断的短诊断，不包含本机路径、API Key、
  `Authorization`、聊天正文或完整请求/响应。

## 19. 任务管理删除与队列联动

- **官方操作边界**：任务的归档、取消归档、删除与重命名只调用官方 `codex app-server` 的
  `thread/*` 接口；CXS 不直接改写 `state_5.sqlite`、不手工删除或移动 rollout 分片。
  每项操作前重新探测桌面进程，检测到 Codex 启动时当前及剩余项返回 `aborted`。
- **删前备份索引 fail closed**：开启删除前备份时只读一次全量 owner → 分片路径首行索引；首行按完整行有界读取（上限 64 MiB）。任一目录读取/遍历失败、分片首行不可读（含被独占锁定）或超出上限、首行非合法 JSON 或缺少有效归属 ID、`sessions`/`archived_sessions` 路径存在但非目录时，索引与分片列表接口均显式报错并在拉起官方 app-server 删除前中止（不写删除标记、不取消队列项、无备份动作），绝不返回静默漏片的残缺列表放行删除；不存在的会话根目录、`.bak` 备份与非分片普通文件等明确无关节点正常跳过，合法嵌套目录分片正常入索引。
- **删除标记防复活**：`manage_codex_tasks(action = "delete")` 仅对官方返回 `Done` 的任务写入
  CXS 管理数据目录下的 `deleted-task-tombstones.json`。该文件为排序去重后的 UUID 字符串
  JSON 数组，不存路径、标题或正文，也不写入 Codex 目录；写入采用临时文件原子替换，重复记录幂等。
  `Failed` / `Aborted` 的任务不记录标记（全为失败/中止时不创建文件）。
- **只读盘点口径**：`list_codex_tasks`、`get_codex_task_detail`、目录定位与报告导出统一读取删除标记。
  标记只作用于「`state_5.sqlite` 无对应行时的孤立分片兜底」分支：已成功删除但仍残留分片的任务不再
  以孤立分片身份复活；本来就未写入 `state_5` 的孤立分片仍正常列出；同一 UUID 之后重新写入 `state_5`
  （视为新任务）时不受标记影响、正常展示。标记文件缺失或内容损坏时按空集合处理，不影响只读列表。
- **删除成功联动队列**：在同一 `ExecutionGate` 保护下，仅对官方删除成功（`Done`）的任务同步取消
  （移除）对应 `Pending` 队列项——普通待执行项与待副本验收项都会被取消移除，而不是被放行——并持久化
  队列文件、发出 `auto-repair-changed` 事件。`Failed` / `Aborted` 的任务保留原有 `Pending` 项及其
  `requiresValidation` 标志；非 `Pending` 项与修复历史文件不被改动。锁顺序保持
  `auto_repair_mutation → auto_repair`，在释放队列锁之后再发送事件。归档、取消归档与重命名不触碰队列。

## 20. 单入口多 Key 池与稳定额度路由

- **单入口 Key 池与零自动迁移**：`entries.<entry_key>`（`UpstreamEntry`）可含 `keys` 元数据数组
  `[{ id, label, enabled, priority }]`；`EntryKeyMeta` 启用 `deny_unknown_fields`，拒绝任何多余字段，
  绝不把明文密钥写进 `config.json`。未写 `keys`（缺省）等价于 `[{ id:"default", label:"默认 Key", enabled:true, priority:0 }]`，
  保存配置时不向无 `keys` 的旧入口自动写入 `keys` 字段；显式写 `keys: []` 表示空 Key 池（不注入 `default`，
  无可用候选时 fail closed）；不自动合并、改名或故障转移串联 `kimi` / `kimi2` 等独立入口。
- **受控密钥存储**：`SecretsStore` 按 `(entryKey, keyId)` 独立加解密与落盘（Windows DPAPI、macOS/Linux 权限收敛），
  `keyId = "default"` 直接复用旧 `secrets.json` 中的 `entryKey` 存储槽位（旧单密钥零迁移），非 `default` 使用
  `entryKey::keyId` 存储键（`keyId` 仅允许 ASCII 字母、数字、`-`、`_` 且 ≤64 字符）。日志、`config.json`、导出与前端
  只出现 `configured` 与脱敏掩码（如 `sk-...a1b2`），绝不出现明文。macOS/Linux 使用 `local-file:` 受控格式，
  每次写入设置父目录 `0700` 与文件 `0600`，权限设置失败或写入后权限位复核不符即 fail closed。
  批处理详情（含备份路径说明）同时识别 `/` 与 `\` 分隔符只保留末段文件名（空、根或末端分隔符显示「备份已创建」），再经统一脱敏输出。
- **Key 管理 IPC（独立于 `save_config`）**：
  - `set_entry_api_key`：支持 `{ entryKey, keyId, apiKey }`（`keyId` 缺省为 `default`），同时兼容旧调用 `{ key, apiKey }`；
    立即热更新运行中代理的内存密钥表并触发一次余额刷新。
  - `delete_entry_api_key`：接收 `{ entryKey, keyId }`（`keyId` 缺省为 `default`），删除对应密钥并同步运行中内存表；
    旧 `clear_entry_api_key` 保持不变。
  - `get_entry_key_statuses({ entryKey })`：返回裸数组 `[{ keyId, configured, masked }]`（`default` 排首位，
    合并配置元数据与已存储密钥的 keyId）；旧 `get_entry_api_key_statuses` 返回结构保持不变。
- **共享额度快照**：`balance_poll` 启动立即、之后每 5 分钟以及收到手动刷新信号时，轮询每个启用入口下**全部启用的 Key**
  （停用 Key 不轮询；未配置 Key 或关闭用量查询不发请求且不写失败快照），把每个 Key 的 `QuotaRow`、结构化窗口、状态、时间与递增序号写入
  进程内共享快照池。`get_balances` 在每个路由原有字段（含旧 `rows`）之外新增 `keys` 数组：
  `[{ keyId, label, enabled, priority, configured, masked, rows, status, fetchedAtMs, cooldownUntilMs, windows }]`。
  旧无 `keys` 单 Key 路由的顶层 `rows` / `status` 与原先完全一致；代理路由只读同一共享快照做选择，绝不自行发起额度请求。
  刷新并发与去重只减少等待与重复请求，不改 5 分钟轮询节奏、单入口单次池锁原子提交或选择/冷却/轮次/代次语义：单入口内并发查询 Key worker ≤2（按原索引回填保持配置顺序），
  后台多入口并行 lane ≤2；后台与手动所有额度 HTTP 查询共享全局并发上限 ≤4，并进程级复用同一 `ureq::Agent`（保留 10s 超时），网络与 JSON 解析均在锁外完成。
  同入口后台与手动刷新按 single-flight 复用同一在途任务（仅入口相同且查询/启用 Key 配置与逐槽凭据代次签名一致时复用）：领先者完成一次提交、写一次 UI 缓存并在实际更新后 emit 一次，
  等待者共享结果不重复 emit；换凭据或查询配置变化另起独立 flight，旧 flight 写回仍由 `round_id` 与 `generation` 拒绝；不同入口独立推进，flight 收尾即从内存表移除槽位不残留。
  凭据实际增改删（有代理句柄经 `ServerHandle::set_entry_key_secret`，无句柄 IPC 直接对共享池对应槽位）失效该槽位旧快照与冷却；
  同一凭据重复设置不失效。新 handle 首次 `configure_pool` 绑定已有共享池（含重启原样配置）不清空代次/快照/冷却，同 handle 二次重配置只失效实际变化槽位。
  其它 Key 的快照/冷却、粘性映射与历史 Key 备注不受影响；轮询发起前捕获代次并在写回时条件校验，在途旧轮询结果在代次不符时丢弃；
  每次上游尝试（含备用）亦先捕获代次，配额错误写冷却与切换备用前、备用成功提交粘性映射前均在同一池锁内校验代次未变，在途旧凭据结果可回传客户端但不写旧冷却/粘性状态。暂时失败仅在同一凭据同一查询上下文下保留已知窗口/rows/seq。
- **启动额度临时（provisional）映射与整轮原子发布**：`balance_poll` 按入口先在 `key_pool` 锁外完成本轮所有启用 Key 的查询与解析，
  同入口后台轮询与手动刷新并发或嵌套时，轮询开始分配递增 `round_id`，整轮提交仅接受 `round_id > latest_completed_round` 的轮次：
  被更新轮次取代的旧轮整轮拒绝（不写任何槽位快照、不写 `balance_rows`，手动 `poll_entry` 返回当前缓存且不重复广播）；凭据代次仍逐槽校验，防换 Key 过期写回。
  UI 写回侧 `PollRoundOutcome` 另携带 `round_id`，并以 `balance_rounds` 记录每入口 UI 已写入轮次：即使两个池已采纳轮反序释放池锁后回写，
  `apply_poll_outcome` 也仅在 `accepted && round_id > 已写入轮次` 时更新 `balance_rows`（固定先锁 `balance_rounds` 后锁 `balance_rows` 短临界区，锁外 emit 且仅实际更新时 emit），旧轮与拒绝轮返回当前缓存。
  无 reset 配额冷却解除须同时满足快照 `seq` 前进且成功观测时间 `fetched_at_ms` 严格晚于冷却写入 `set_at_ms`（同毫秒、更早旧观测或失败 `fetched_at_ms=None` 均保持冷却；
  后续真正更晚的成功观测即可解除，不限制窗口种类/空结果/耗尽快照，耗尽仍由候选资格排除）；reset 到期冷却与凭据失效清冷却语义不变。
  再在同一次池锁内一次性写入各槽位快照（逐槽仍按发起时捕获的凭据代次条件写回，单槽换 Key/失败只影响本槽，不阻断其它健康槽位），
  避免首轮先成功的 Key 单独暴露半轮证据。仅当入口 `balance::resolve_query(route).is_some()` 且当前所有候选均缺乏有效额度窗口证据
  （沿用 `CandEval`：`month`/`week`/`five_h` 已知 `remainingRatio` 即有效；失败快照、成功空结果、`pct` 未知、已过 reset 窗口都不算）时，
  新建粘性映射标为 `provisional`（`quota_expected=false` 或已有有效证据建映射不标）。`provisional` 映射在尚无有效证据时保持原选择与临时状态；
  一旦任一候选出现有效额度证据，下一次 `select_key` 仅对该 `provisional` 映射按既有月/周/5h 策略重选一次并转为正常粘性（健康普通映射在候选集内保持粘性，不因后续排名更优而切换）。
  临时映射若已冷却或已知耗尽则失效并另选健康候选，全部不可用返回 `None`（代理按现有 429 `entry_keys_unavailable`），绝不回退不可用 Key；
  备用 429 成功后 `commit_mapping` 仍提交正常固定映射。月/周/5h 排序与 30 分钟空闲重选规则不变。
- **结构化窗口状态**：只从结构化 `QuotaRow` 的 `pct`（已用百分比）、`window_secs` / 标签映射与 `reset_at_ms` 生成
  `{ kind:"5h"|"week"|"month"|"month-code", remainingRatio, resetAtMs, exhausted, fetchedAtMs }`，绝不反推格式化 `reset` 文本。
  `remainingRatio` 为 `(100 - pct)/100`（未知 `pct` 为 null，不当 0）；`pct >= 100` 或剩余比例为 0 记 `exhausted=true`。
  `resetAtMs` 已过则解除基于时间的冷却并将旧 `exhausted` 与 `remainingRatio` 视为未知（`exhausted=false, remainingRatio=null`），
  等待下轮快照确认。Kimi 不生成 `week` 窗口，月度主窗口优先 `month-code`，缺失才回退 `month`；其他提供商可含 `week`。
- **资格与排序（仅新会话、空闲重选、额度错误重选时计算）**：候选必须 `enabled` 且已配置密钥；任一已跟踪窗口
  已知耗尽且 reset 未到、或处于有效错误冷却中的 Key 被排除（Kimi `month-code` 耗尽即排除即使 `month` 有余）。
  排序键依次为：含已知窗口的一组优先于全未知组（usage 未知不视为 0 也不视为充足）；月主窗口 `resetAtMs` 近者优先
  （无未来 reset 排后）→（有 week 语义的提供商）week `resetAtMs` 近者优先 → `5h` `resetAtMs` 近者优先 → 月主窗口
  `remainingRatio` 高者优先（再比 5h 剩余比例）→ `priority` 数值升序、`keyId` 字典序升序稳定决胜。
- **稳定映射与空闲重选**：内存粘性映射键为 `entry + 作用域`，作用域优先取请求体 `prompt_cache_key`（前缀 `pk:`）
  或 `conversation_id`（前缀 `conv:`）等真实稳定字段，绝不使用 `previous_response_id`、绝不哈希正文；无稳定字段时
  使用 `entry + model` 作用域。映射值含 `{ keyId, lastUsedAt }`，容量上限 4096（超出淘汰最久未使用）。每次请求刷新
  `lastUsedAt`：普通映射与临时映射的资格统一以当前合格候选集合 `cands`（启用、已配置、无活动冷却且月/周/5h 未已知耗尽窗口）为准——
  映射 Key 仍在集合中且距上次使用不足 1800 秒（30 分钟）时保持原 Key 不改（健康普通映射不因其他 Key 排名更优或普通快照波动而切换；
  临时映射另按首次有效额度确认规则一次转正）。当前映射 Key 一旦已知耗尽（reset 未到）、冷却、停用或凭据缺失而离开集合，
  下一次选择立即改走既有 `ranked_ids` 选剩余最优（无需先打一次旧 Key 429）；全部候选不在集合内时返回 `None`（fail closed，代理按现有 429）。
  reset 已过或未知快照（`pct` 未知）不误判耗尽。已知 `resetAtMs` 到期（`now >= resetAtMs`）后，候选资格在下一次请求上游尝试前的
  候选评估中立即恢复（同边界解除基于时间的冷却，不等待 30 分钟空闲，也不依赖必须成功的新一轮轮询；失败/旧快照不会令已过 reset 的窗口继续耗尽），
  但恢复只解除失效、不强制回切：仍在 `cands` 内的健康当前映射保持原 Key 且不额外发上游请求，恢复 Key 仅按既有策略在新映射、当前映射失效、
  临时映射首轮确认、备用选择或 30 分钟空闲重选时参与排序被选中（reset 已过窗口的 `remainingRatio` 按未知处理直至下轮快照确认）。
  空闲满 30 分钟或无映射时同样按上述排序重算，仍当前 Key 最优则保持并刷新时间。内存映射有界。
- **配额错误冷却与一次切换**：只对 HTTP `429` 且错误语义明确为配额耗尽（如 `insufficient_quota` / `quota_exceeded` /
  `usage_limit_reached` / 额度不足或耗尽等）触发切换；非配额 429（如 RPM 限流）、401/403、413、5xx 以及已开始流式输出
  的响应绝不切换。配额错误按具体窗口记录冷却：窗口内快照有未来 `resetAtMs` 时冷却到该 reset，否则冷却到下一次快照更新
  （序号前进），不猜固定周期。仅当响应尚未向客户端写出任何字节时允许切换最多一次；备用请求成功（HTTP < 400）后才把
  粘性映射更新为备用 Key，备用失败保留原映射（旧 Key 因错误冷却在后续选择中回避）并直接回传备用响应。所有其他 Key 均冷却
  或无可用备用时，向客户端原样回传本次原始配额错误状态、响应体与上游恢复头（如 `Retry-After`）。
- **余额制（DeepSeek）多 Key 路由（与套餐 Plan 模式严格分离）**：
  - **模式与结构化证据**：仅当路由额度语义提供商为 DeepSeek（`template="deepseek"`、DeepSeek 预设或自动识别 `api.deepseek.com`）
    时进入余额模式；Kimi/GLM 等继续走 Plan 月/周/5h 窗口逻辑（一行不改），Unknown 或关闭用量查询（`template="none"`）不误判余额。
    共享快照在原有 `seq` / `fetchedAtMs` / `query_tag` 之上附带结构化 `BalanceInfo { amount, currency, available }`，
    复用声明式模板的 `rows_path` 与 `eval_path` 直接从 `balance_infos` 条目 `total_balance`、`currency` 与根级 `is_available` 解析，
    **绝不从 `detail`（如 `¥110.00`）展示文本反推**。同凭据同查询暂时失败保留上次成功余额，查询上下文或凭据变更后不沿用；
    路由本身绝不发起余额查询请求，也不引入额外 UI 配置、估算成本或低余额 reserve 阈值。
  - **资格与粘性**：在 `enabled`、已配置、无活动冷却之外，仅当存在结构化余额证据且 `available == Some(false)` 或 `amount <= 0` 时排除；
    余额未知（`None` 或 `available` 字段缺失）不视为耗尽，不能因此切换健康映射。普通与临时映射仍须在当前合格候选集合内才保持粘性：
    健康小余额映射即使其他 Key 余额更大也保持不切换；当前映射 Key 余额变 0、`available=false` 或进入冷却而离开候选集时，
    下一次选择立即改选剩余最优（无需先打一次旧 Key）；全部候选不合格返回 `None`（fail closed）。
  - **排序、基准币种与临时映射**：仅在新建映射、当前映射失效、既有空闲（30 分钟）重选或临时映射转正重选时排序，同币种内 `amount` 大者优先，
    `priority` 与 `keyId` 仅作决胜。余额排序的基准币种：当前映射 Key 的币种在合格候选中仍有可用项则优先沿用；否则（含当前币种已无合格候选）
    回退到候选中 `priority` 最小（再按 `keyId`）且已知余额 Key 的币种。不同币种从不按数值直接比较、不换算汇率：基准币种组排在非基准币种组之前，
    非基准币种之间不比较金额而按 `priority`、`keyId` 排序；已知可用余额组排在余额未知组之前（未知余额按 `priority`、`keyId`），
    排序键为纯字典序元组保证全序传递。余额模式下「有效额度证据」指候选中存在已知结构化余额：无快照时新建映射为 `provisional`，
    首轮有效余额快照后下一次 `select_key` 按上述策略纠正一次并转为正常粘性；失败查询保持 `provisional`；未开启查询的入口不标 `provisional`。
  - **余额不足错误与一次切换**：仅 DeepSeek 路由在 HTTP `402` 或 `400`/`429` 响应体明确含 `insufficient balance` / `insufficient_balance` /
    `balance_insufficient` / `余额不足` 时识别为余额不足；普通 400、RPM 限流 429、401/403/413/5xx、已开始的流式输出，以及非 DeepSeek 路由的 402，
    一律不切换。识别后给该 Key 记无固定周期冷却（`seq` 前进且 `fetched_at_ms` 严格晚于冷却时刻的成功快照后解除，解除后仍受余额资格复核），
    尚未向客户端写出任何字节时最多切换一次备用 Key。凭据代次保护（在途旧凭据结果不写冷却/映射）、备用成功（HTTP < 400）才 `commit_mapping`、
    备用失败保留原映射并回传备用响应、无备用时原样回传原始状态/正文/`Retry-After` 与最近 Key `label` 记录规则均与套餐路径一致。
- **安全与兼容**：每次转发（含重试）都剥离入站 `authorization` / `chatgpt-account-id` / `x-api-key` / `api-key`
  与 hop-by-hop 头，以当前选中的池化 Key 替换 `Authorization: Bearer ...`，绝不透传官方 token 或 `PROXY_MANAGED`。
  无 `keys` 的旧单 Key 路由走原代码路径，行为、模型目录、`/health` 与 `kimi2` 独立入口均不变。
- **任务最近使用 Key 备注名的归属与记录时机**：仅当请求体 `prompt_cache_key` 或 `conversation_id` 完整解析为非 nil
  UUID 时归属该任务（规范化为小写连字符 UUID），其他稳定 ID 一律不猜测归属，也不读取 `previous_response_id` 或哈希正文。
  仅在实际拿到上游响应并确定最终回传给客户端的 Key 后记录其备注名 `label`（含配额切换后的最终成功 Key、无备用可用时实际应答的
  Key、单 default Key 的 `默认 Key`；label 为空时与配置层规则一致回退）；上游连接失败或中途被切换替换的 Key 不记录。绝不记录
  API Key 明文、掩码或请求正文。
- **任务最近使用 Key 备注名的持久化与展示契约**：独立存于 CXS `data_dir` 的 `recent-key-usage.json`
  （`{ threadId: { entryKey: { label, usedAtMs } } }`，label ≤64 字符，单任务最多 64 个入口记录、全表最多 4096 条并按最旧
  `usedAtMs` 淘汰，文件读取上限 4 MiB）。内存更新与写盘解耦：请求路径只更新内存小表并用容量为 1 的有界通道 `try_send` 非阻塞通知
  单后台 worker；worker 按 250 ms 固定窗口去抖合并，克隆快照释放表锁后再序列化与原子替换写盘；提供同步 `flush()` 屏障（发送 `Flush` 命令与等待 ack 共享有界截止时间预算，写盘失败/超时如实返回 false），并在存储释放前以有界预算自动收尾 flush
  自动收尾 flush；应用层由 Tauri `RunEvent::ExitRequested`/`Exit`（覆盖托盘 `app.exit` 与更新退出）及托盘「退出」菜单、更新安装退出显式触发有界 flush；文件缺失、损坏或超限时按空表容错，写盘失败只记脱敏告警不影响转发。`TaskSummary` 增加可选 `recentKeyLabel`
  （camelCase，`None` 时省略），由应用壳在 `list_codex_tasks` / `get_codex_task_detail` 按任务当前聚合入口补充
  （core 纯盘点保持 `None`）：仅当 `model_provider == "halcyon"` 且 `model` 经统一 `parse_aggregated_model` 严格解析为
  `hcy-<entry_key>/<real_model>` 时取 `entry_key` 查询 `(threadId, entry_key)`；非 halcyon、模型缺失/非法或该任务在当前入口
  尚无使用记录（如刚切换到另一入口但尚未产生上游请求）时均为 `None`，绝不跨入口借用最近 label。`UnifiedTask` 与任务导出报告均不携带
  该字段。删除或停用某 Key 不抹除该入口的历史 label（直到该入口下一次有归属请求记录覆盖）。
