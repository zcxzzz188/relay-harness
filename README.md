# Relay Harness

> **v1.0.0** — Windows 上的邮件驱动多 Agent 桌面工作平台（Tauri 2 + React + TypeScript + Rust）。
>
> *English Summary: **Relay Harness** is a Windows desktop multi-agent workspace built with Tauri 2, React, TypeScript, and Rust. It combines a group-chat UI (where local AI coding CLIs act as chat members) with an email-driven execution loop: an external dispatcher (Muse) or the user sends `[HARNESS] <id> DISPATCH` emails, the desktop app polls Gmail via IMAP, runs local agents inside project directories, and replies with `[HARNESS] <id> DONE` reports and attachments over SMTP.*

---

## 前置条件清单（请先核对）

> **重要提醒**：三个 Agent 各自依赖**付费订阅或自行充值的 API Key**，没有任何一项账号的话 Relay Harness 无法实际执行 Agent 任务。**只配置其中一部分 Agent 也可以正常使用**（例如只配 Gemini + GPT），未配置的 Agent 对应不可用（在会话或 DISPATCH 准入里避开它即可）。

| 依赖项 | 用途 | 缺失会怎样 |
| --- | --- | --- |
| **Windows 10 / 11（64 位）** | 运行环境（依赖 Windows Job Object 进程树管理与 WebView2） | 无法编译或运行 Windows 原生进程树控制与桌面端 |
| **Rust 工具链**（`rustc` / `cargo` + MSVC Build Tools） | 编译 Tauri 2 Rust 后端 | `cargo test` 与 `cargo tauri build --no-bundle` 无法执行 |
| **Node.js 18+**（含 `npm`） | 安装前端依赖、执行 `tsc && vite build` | 无法构建 React 前端界面 |
| **Gmail 账号 + 16 位应用专用密码**（非 Google 登录密码） | IMAP 收取 `DISPATCH` 邮件、SMTP 回发 `DONE` 邮件 | 邮件闭环不可用（桌面端仍可作为本地群聊工具使用） |
| **Antigravity CLI（`agy`）+ Google AI Pro 订阅** | 驱动 **Gemini** Agent（主力编码/调试/测试） | Gemini 不可用，派给 Gemini 的步骤会执行失败 |
| **Codex CLI（`codex`）+ ChatGPT 订阅** | 驱动 **GPT** Agent（默认独立审查/验收） | GPT 不可用，派给 GPT 的审查或执行步骤会失败 |
| **Claude Code CLI（`claude`）+ DeepSeek API Key（需自行充值）** | 驱动 **DeepSeek** Agent（算法/推理），同时用于语义路由、Watchdog 循环检测与 DISPATCH 兜底解析 | DeepSeek 不可用；若未填 DeepSeek API Key，语义路由、Watchdog LLM 判断和 DISPATCH 模型兜底解析也会自动降级为纯规则模式 |

---

## Relay Harness 是什么

Relay Harness 将多个本地 AI 命令行 Agent 汇聚到同一个 Windows 桌面群聊窗口中，并提供基于 Gmail 的远程任务派发与回执闭环：

- **本地群聊协作**：把 Gemini、DeepSeek、GPT 当作群成员，在同一会话中共享上下文、切换项目工作目录、查看实时流式执行过程（思考 / 命令 / 文件读写 / 工具调用）。
- **邮件远程闭环**：外部调度端（如 Muse）或你本人通过 Gmail 发送 `[HARNESS] <id> DISPATCH` 邮件，本地桌面端轮询拉取、调度本地 Agent 执行，完成后回发 `[HARNESS] <id> DONE` 报告与附件。

---

## 整体架构

```text
Muse（外部调度端，或手动发件：只做派发 + 通知）
   │
   │  发送 [HARNESS] <id> DISPATCH 邮件（可选附带输入附件）
   ▼
Gmail（IMAPS 993 / SMTP 587 STARTTLS · 465 隐式 TLS）
   ▲                                      │
   │ 回发 [HARNESS] <id> DONE 邮件          │ 桌面端后台轮询 IMAP（默认每 30 秒）
   │ （摘要 + 产物路径 + 审查结论 + 附件）   ▼
Relay Harness 桌面端（Tauri 2 + Rust 后端 + React 群聊前端）
   ├── 规则解析器 + 可选 DeepSeek 模型兜底解析（Tier 1 / Tier 2）
   ├── 路由与队列调度（会话级 FIFO 邮件队列 / 本地消息即时打断 / 失败接管）
   ├── 本地 Agent CLI 执行层（过程事件流、Watchdog、全局权限门控）
   │     ├── Gemini   → Antigravity CLI (`agy`)
   │     ├── DeepSeek → Claude Code CLI (`claude` + DeepSeek Anthropic 兼容接口)
   │     └── GPT      → Codex CLI (`codex`)
   └── 结构化审查结论 `verdict.json` + 附件打包 (`review.zip` / `.txt` 安全重命名)
```

> **职责边界**：Muse 只负责发送 DISPATCH 派发邮件与接收 DONE 通知，不直接访问本机文件系统；所有文件读写、命令执行、权限审批与日志留痕均在本地桌面端完成。

---

## 支持的 Agent

| Agent | 底层 CLI | 默认角色倾向 | 默认配置（`agent-roles.json`） | 登录 / 鉴权方式 |
| --- | --- | --- | --- | --- |
| **Gemini** | Antigravity CLI (`agy`) | 写代码、修 bug、写测试、重构 | `gemini-4-neon`（`high`） | 安装 `agy` 并完成 Google AI Pro 账号登录 |
| **DeepSeek** | Claude Code CLI (`claude`) + `https://api.deepseek.com/anthropic` | 算法、复杂逻辑、数学推理 | `deepseek-flash`（`high`） | 安装 `claude`，在配置中填写自行充值的 DeepSeek API Key |
| **GPT** | Codex CLI (`codex`) | 审查、验收 | `gpt-6.3-astra`（`high`） | 安装 `codex` 并完成 ChatGPT 订阅账号登录 |

> **角色是默认路由偏好，不是固定分工**：
> - 在群聊中可以 `@Agent` 或在选择器中指定任意 Agent 执行任意任务；
> - 在 DISPATCH 邮件步骤中可以显式指定 Agent、模型与推理强度；
> - 模型指定失败时不静默回退，会在日志和 DONE 中写明要求模型、来源与实际模型；实际型号以执行端可核实的信息为准，未提供的如实标注。
> - 在应用右上角「设置」中可随时修改各 Agent 的模型与推理强度（保存到 `agent-roles.json`）。

---

## 核心功能

- **群聊 UI**：多会话侧边栏、实时流式过程事件面板（思考、终端命令、文件操作、工具调用、Watchdog）、拖拽/选择文件上传与图片预览。
- **会话与共享上下文**：
  - 支持各 CLI 原生会话续聊（`agy --conversation`、`claude --resume`、`codex resume`），并在需要时注入跨 Agent 共享历史。
  - **按模型计算上下文配额**：按目标模型的上下文窗口计算 token 预算，默认配额为 **50%**（可在基础设置或 `harness.config.json` 通过 `context_quota_percent` 调整，范围 `5–90`），同时受共享消息条数上限（默认 `100`）与大小上限（默认 `200 KB`，硬上限 `300 KB`）约束。
  - 超出预算时自动将较早历史滚动压缩为结构化摘要，并执行关键结论/路径/哈希/待办项完整性审计。
- **项目与工作目录**：添加、重命名、删除本地项目目录，将多个会话绑定到项目，Agent 在对应项目目录中执行；DISPATCH 邮件可通过 `项目：` 字段按项目名或本地路径绑定目录。
- **全局执行权限**：
  - `完全控制`（`FullControl`，默认）：Agent 直接读写文件与运行命令，不中途停下询问。
  - `请求申请`（`AskApproval`）：Agent 执行写文件、跑命令等敏感操作前，在聊天流中弹出批准/拒绝按钮，等待用户决定。
- **长任务循环与看门狗（Watchdog）**：
  - 单步默认最长运行时间 6 小时（21,600 秒），适合长周期编码与调试任务。
  - 内置空闲与死循环检测 Watchdog（可在设置中开关），结合最近轨迹判断是否正常推进，避免误杀长耗时任务。
- **审查分离与 `verdict.json`**：
  - 自动识别独立审查步骤（如 GPT 审查），提取结构化结论（`通过` / `不通过` / `未明确`、理由与原始结论行），持久化到 `<data_dir>/attachments/<session_id>/<task_id>/verdict.json`。
  - 后续步骤启动前读取 `verdict.json`，避免审查结论被后续执行步骤覆盖或误判。
- **队列 / 打断 / 接管**：
  - **邮件任务 FIFO 队列**：同一会话内多个 DISPATCH 任务按先入先出顺序串行执行。
  - **本地消息打断**：在运行中的会话发送本地消息时，立即抢占并终止当前步骤进程树；被抢占的邮件任务暂存为挂起状态，待本地消息处理完后自动续跑。
  - **失败暂停与接管**。Codex 账号池额度耗尽时等待自动恢复。其他异常保留邮件任务的已完成步骤和进度，允许在会话中手动接手。
- **邮件可靠投递与附件打包**：
  - DONE 邮件使用固定 RFC 5322 `Message-ID`、15s / 30s / 60s 退避重试（最多 3 次），重试前及 SMTP 超时后通过 Gmail IMAP 核查已发送/收件箱，配合磁盘原子标记（`done_sent/<task_id>.json`）降低重复发信风险。
  - DONE 附件超过 5 个或总大小超过 5 MB 时自动打 `review.zip`（总上限 20 MB）；为避免 Gmail SMTP `552 BlockedMessage` 拦截，`.ps1` 等脚本/可执行扩展名自动追加 `.txt`（例如 `run.ps1` → `run.ps1.txt`）。
- **检查点支持**：DISPATCH 协议支持 `检查点：` 字段（如 Muse 侧常用的 5 个检查点时间点），桌面端解析并存档到任务记录中，配合外部调度端定时跟进。

---

## 获取 Gmail 应用专用密码（必做，否则无法收发邮件）

Gmail 不允许第三方 IMAP/SMTP 客户端直接使用 Google 账号登录密码，必须使用 16 位「应用专用密码」：

1. 打开 Google 账号安全页：[https://myaccount.google.com/security](https://myaccount.google.com/security)（Google 账号 → 左侧「安全性」）。
2. 在「您登录 Google 的方式」下找到 **两步验证（2-Step Verification）** 并开启（未开启两步验证无法创建应用专用密码）。
3. 开启后进入应用专用密码页面：[https://myaccount.google.com/apppasswords](https://myaccount.google.com/apppasswords)（或在 Google 账号顶部搜索框直接搜索「应用专用密码」/「App passwords」）。
4. 输入应用名称（例如 `Relay Harness`），点击「创建」。
5. 复制页面生成的 **16 位应用专用密码**（格式类似 `abcd efgh ijkl mnop`，去掉空格或保留空格填入配置均可，后端会自动处理首尾空白，建议直接去空格保存为 16 位连续字符）。
6. 确认 Gmail 网页版设置中未禁用 IMAP 访问（Gmail 网页版 → 设置 → 查看所有设置 → 转发和 POP/IMAP）。

---

## 安装与构建

```powershell
# 1. 克隆仓库并进入目录
git clone https://github.com/<你的用户名>/relay-harness.git
cd relay-harness

# 2. 安装前端依赖
npm ci

# 3. 编译桌面端可执行文件（仅生成 exe，不做 NSIS 安装包）
cargo tauri build --no-bundle
```

编译产物位于：

```text
src-tauri\target\release\harness.exe
```

直接双击或命令行启动 `src-tauri\target\release\harness.exe` 即可打开主界面。如需使用邮件 DISPATCH 闭环，请保持 `harness.exe` 处于运行状态。

---

## 发版与历史安装包（PowerShell 7）

`releases/v<版本>/` 保存各版本历史安装包及更新产物，不进 Git；根目录不保留旧安装包或旧 `harness.exe`，`target/` 的其他编译缓存保留。

应用启动自动检查一次，设置中的“检查更新”可手动重试；发现新版后需用户确认才会下载并安装，界面显示下载进度，Windows 安装器显示安装进度。安装前先完成运行中的任务并退出 harness，装完再打开。v1.0.1 尚无 updater，需要先手动安装一次带此功能的版本。

签名私钥位于 `%USERPROFILE%\.tauri\harness.key`（Git 之外），请自行安全备份；丢失后不能为已安装客户端签发后续更新。不要重新生成或覆盖私钥，不要将私钥内容写入命令行、Git 或报告。

```powershell
# 先统一前后端版本号，生成前端资源后再运行 Rust 测试。
npm test
if ($LASTEXITCODE -ne 0) { throw '前端测试失败' }
npm run build
if ($LASTEXITCODE -ne 0) { throw '前端构建失败' }
cargo test --manifest-path src-tauri/Cargo.toml --locked -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Rust 测试失败' }
$env:TAURI_SIGNING_PRIVATE_KEY = Join-Path $env:USERPROFILE '.tauri/harness.key'
$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = ''
cargo tauri build
if ($LASTEXITCODE -ne 0) { throw '构建失败，禁止清理或发布' }
pwsh -NoProfile -File .\scripts\post-build.ps1
if ($LASTEXITCODE -ne 0) { throw '归档失败，禁止发布' }
cargo test --manifest-path src-tauri/Cargo.toml --locked --test updater updater_local_signed_archive_download_without_install -- --ignored --exact
if ($LASTEXITCODE -ne 0) { throw '更新包验签失败，禁止发布' }
```

**每次构建成功后都必须运行 `scripts/post-build.ps1`**：归档产物、校验哈希后清理重复文件，并生成该版本 `latest.json`。脚本只处理根目录和 `target/release/bundle/nsis/` 的 Harness 产物，不清空其他 target 缓存，不删除历史版本。

发版时把 `releases/v<版本>/` 的安装包 `.exe`、更新包 `.nsis.zip`、签名 `.nsis.zip.sig` 和 `latest.json` 四项一起上传到对应 GitHub Release；`latest.json` 的版本、URL 和签名由脚本从本次构建生成。客户端固定读取 `releases/latest/download/latest.json`，漏传它会导致检查失败；首次发布这些附件前旧 Release 上的 404 会明确提示检查失败。

Tauri 2 通过注册官方 updater 插件启用更新，没有旧版 `updater.active` 字段；为按本项目约定生成 `.nsis.zip`，使用官方 `bundle.createUpdaterArtifacts: "v1Compatible"`。生产更新接口保持 HTTPS 和签名校验。

---

## 首次运行配置

### 1. 配置文件实际存放位置

- **运行编译后的 `harness.exe`（正式目录）**：`%APPDATA%\Harness\harness.config.json`（完整路径通常为 `C:\Users\<你的用户名>\AppData\Roaming\Harness\harness.config.json`）。
- **在源码根目录以开发模式运行**（检测到当前目录含 `src-tauri\Cargo.toml`）：读取仓库根目录的 `harness.config.json`（已在 `.gitignore` 中忽略）。
- **自定义路径**：可设置环境变量 `HARNESS_CONFIG_DIR` 覆盖上述默认数据目录。

### 2. 复制配置模板或通过 UI 填写

你可以先把根目录的 [`harness.config.example.json`](harness.config.example.json) 复制到实际配置目录并重命名为 `harness.config.json`：

```powershell
New-Item -ItemType Directory -Force "$env:APPDATA\Harness" | Out-Null
Copy-Item .\harness.config.example.json "$env:APPDATA\Harness\harness.config.json"
```

然后编辑该文件，或直接启动 `harness.exe` 点击右上角 **「设置」** 面板可视化填写并保存：

```json
{
  "gmail_account": "you@gmail.com",
  "gmail_app_password": "xxxxxxxxxxxxxxxx",
  "deepseek_api_key": "sk-...",
  "poll_interval_secs": 30,
  "permission_mode": "FullControl",
  "context_max_messages": 100,
  "context_max_kb": 200,
  "context_quota_percent": 50
}
```

### 3. 逐项配置说明

| 配置项 | 说明 | 默认值 / 范围 |
| --- | --- | --- |
| `gmail_account` | 用于 IMAP 轮询与 SMTP 发信的 Gmail 邮箱地址 | 空（留空则不轮询邮件） |
| `gmail_app_password` | 上一步生成的 16 位 Gmail 应用专用密码（不是 Google 登录密码） | 空（留空则不轮询邮件） |
| `deepseek_api_key` | DeepSeek API Key（驱动 DeepSeek Agent、语义路由、Watchdog、DISPATCH 模型兜底） | 空（不使用 DeepSeek 可留空） |
| `poll_interval_secs` | 后台轮询 Gmail IMAP 的间隔秒数 | 默认 `30`，最小 `5` |
| `permission_mode` | 全局执行权限：`FullControl`（完全控制）或 `AskApproval`（请求申请） | 默认 `FullControl` |
| `context_max_messages` | 共享上下文保留消息条数上限 | 默认 `100`，范围 `10–1000` |
| `context_max_kb` | 共享上下文大小上限（KB） | 默认 `200`，范围 `16–300`（硬上限 `300 KB`） |
| `context_quota_percent` | 按目标模型上下文窗口分配的 token 配额百分比 | 默认 `50`（50%），范围 `5–90` |

- **Agent 模型与路由配置**：在应用「设置 → 模型与路由」中可配置 Gemini / DeepSeek / GPT 各自的默认模型、推理强度，以及语义路由 / Watchdog / DISPATCH 模型兜底解析开关，保存后写入 `agent-roles.json`。
- **项目管理**：在主界面左侧边栏点击添加项目并选择本地文件夹，即可为会话指定工作目录。

---

## Codex 额度重置与自动恢复

邮件任务和本地对话按账号池列表顺序使用首个可用账号。遇到明确的额度错误，当前账号进入冷却。还有可用账号时，使用新账号另开原生线程，带上共享历史和原步骤。额度错误和线程错误同时出现时优先处理额度。单纯的未登录、禁用、会话失效、超时和普通执行错误不会创建额度定时任务。

当账号池额度耗尽，Harness 把原会话、原步骤、账号、可用的原生线程 ID、进度和时间写入任务暂停记录。会话卡片显示预计重置和下次检测时间。多账号使用最早已知的重置时间，额外留出 30 秒。存在未知时间时，从 1 分钟开始按 2 倍退避，最长 60 分钟，已知重置的检测时间更早时优先检测。检测只读取 Codex 官方 `account/rateLimits/read`，不调用“验证可用”或发送试探消息。

- 官方用量明确可用后，Harness 取得会话执行锁、复核任务和准入并保存执行状态。同账号且归属匹配才续接原线程。并发任务跳过已完成步骤，本地任务不会发 DONE。恢复或再次失败都会写入任务日志并在会话里通知。
- 并发邮件任务中，多个步骤同时耗尽额度时各自保留线程，按最早的检测时间共用一次查询。再次耗尽时按步骤编号保留此前的操作摘要。若另有步骤因普通错误失败，任务保留最早未完成的步骤，等待手动接手。
- 等待或检测期间可以按“暂停自动恢复”保留手动接手机会，也可以按“取消任务”终止等待。手动接手优先。已开始执行的步骤使用“打断”。
- Harness 退出期间不检测。重新启动时读取等待记录，过期的立即检测。如果程序在已发起的执行中异常退出，无法确认外部操作是否完成时保留手动接手机会，避免重复执行。
- 此功能只覆盖新版创建的 Codex 账号池等待记录。旧版普通暂停记录保持原状。

## 邮件协议

### 1. DISPATCH（派发）

- **邮件主题**：`[HARNESS] <任务编号> DISPATCH`（支持邮件客户端添加的 `Re:` / `回复：` 等回复前缀；主题主体仍须以 `DISPATCH` 结尾，`DONE` 不作为派发指令）
- **支持的正文字段**（中文冒号 `：` 或英文冒号 `:` 均可）：
  - `任务编号`：使用不含空白的编号（如 `T001`），填写时必须与主题一致
  - `任务`：任务目标与说明
  - `项目`（可选）：已在左侧边栏添加的项目名，或本地文件夹绝对路径
  - `会话`（可选）：复用已有同名会话标题，或以此标题新建会话
  - `准入`（可选）：仅新建会话时生效，限制允许参与的 Agent（如 `Gemini、GPT`）
  - `执行方式`（可选）：`串行`（默认）或 `并发`
  - `发送方式`（后续邮件可选）：`立即执行` 打断当前步骤并优先执行消息，已完成步骤和磁盘产出保留；`排队` 等当前步骤完成后执行，再继续原任务剩余步骤。并发任务会等待当前已启动的步骤结束。不填写时沿用自动恢复/会话 FIFO 排队行为。
  - `步骤`（必填）：编号步骤列表，支持 `1. Gemini：做什么，模型：xxx，推理强度：high` 或 `步骤 1：agent Gemini；做什么：...；模型：...；推理强度：...`；写 `自动` 时按规则/语义路由分配
  - `要求`（可选）：约束条件
  - `返回`（可选）：期望返回的摘要要点
  - `返回文件`（可选）：每行填写一个 Windows 绝对文件路径，可以包含空格，不加说明、列表符或通配符。也可以写 `审查所需`（由审查步骤挑选）
  - `检查点`（可选）：外部调度端（Muse）的定时检查时间表（例如 5 个检查点：`+10m / +25m / +45m / +75m / +120m` 或具体时刻 `15:50 / 16:20 / 16:50`）
- **输入附件**：DISPATCH 邮件可附带文件，桌面端自动保存到对应项目根目录（未指定项目时存入 `<data_dir>/attachments/<session_id>/<task_id>/input`），重名自动编号不覆盖，脚本/可执行扩展名自动追加 `.txt`。

### 派发前校验

步骤编号从正整数开始，按递增顺序排列。模型和推理强度跟在步骤同一行，独占一行仅用于接手字段。普通派发支持 `low`、`medium`、`high`、`xhigh`、`max`、`ultra` 六档，兼容旧中文写法。GPT 内置默认值为 `gpt-6.3-astra` 和 `high`，已有的用户模型设置及显式模型优先。模型有能力限制时选择最接近的可用档位，同距离优先较低档。DeepSeek 按其支持范围映射。日志分别记录请求档位和传给 CLI 的映射值，执行端是否采用以其实际回报为准。

无效步骤、未知准入成员、非法档位和错误路径会在执行前报错。已有会话沿用原准入，显式步骤不能越过准入。自由格式邮件可用 DeepSeek 提取字段，原文明确指定的会话、项目、执行方式、准入和返回文件优先。解析结果仍需校验，截断的结果不会派发。需要模型解析的正文超过 12,000 字时会提示改用编号步骤，规则解析成功的邮件不受此限制。接手控制和已识别的协议错误不会交给模型改写。

```text
步骤：
1. GPT：检查构建结果，模型：gpt-6.3-astra，推理强度：high
返回文件：
D:\reports\build result.md
D:\reports\checks.txt
```

审查步骤可单独输出一行 `{"verdict":"通过","reason":"测试及验收项均满足"}`。`verdict` 支持 `通过`、`不通过`、`未明确` 或 `PASS`、`FAIL`。结构化结论优先，值非法或多个结构化结论冲突记为“未明确”。未提供 JSON 时兼容旧的明确结论行。仅将明确要求审查或验收的步骤作为审查来源，执行步骤的自述不能作为批准。

同任务跟进请复用原任务编号；正文编号须与主题一致。Harness 按任务编号定位原会话并复用任务记录，不创建重复任务；会话消息中显示发送方式。暂停时普通跟进会继续原失败步骤并保留已完成步骤。正常跟进仍按上面的 `步骤` 格式填写，例如：

```text
任务编号：T103
任务：继续检查，不放弃已有成果，不降低验收门槛
发送方式：排队
步骤：
步骤 1：agent GPT；做什么：基于已有报告继续完成原任务
```

邮件接手使用同一 DISPATCH 主题，以 `操作：接手` 明确区分普通跟进：

```text
任务编号：T103
操作：接手
接手步骤：1
接手Agent：GPT
模型：gpt-6.3-astra
推理强度：max
任务：继续原任务，不放弃已有成果，不降低验收门槛
```

`接手步骤` 必填，须为当前暂停步骤编号；`接手Agent`、`模型`、`推理强度` 均可省略，分别默认原步骤的 Agent、模型、强度。切换 Agent 时未指定模型则取该 Agent 的配置；切换模型后原强度不合法时取新模型默认强度，显式指定非法强度会报错。合法强度来自统一的 Agent/模型能力表，不使用全量选项并集。

接手邮件不填写普通 `步骤`；它与 UI 接手走同一执行链路，在原会话上下文继续失败步骤，保留已完成的工作，再按原顺序独立执行剩余步骤并发送 DONE。后置审查重新独立执行，不用接手前的旧审查通过结论验收新结果。未知任务、非暂停任务、错误步骤或非法配置会在会话中显示错误，不标记为已处理，也不会让模型兜底解析将接手误当成普通任务。同一封邮件仍按 Message-ID 去重；不同后续邮件分别处理，其 DONE 重试按各自邮件标识去重。

报告类任务只有在要求的文件、章节、声明的逐条覆盖及输入 SHA/大小均通过核验后，才可覆盖异常进程/协议终态；仅文件存在、日志中出现“已生成”或报告含“失败”字样都不决定任务结果。取消和打断仍按原取消语义处理。该技术核验不将报告中的“不符合”“未核实”改成通过，不替代报告本身的内容审查。

### 2. DONE（回执）

- **邮件主题**：`[HARNESS] <任务编号> DONE`
- **正文格式**：

```text
任务编号：T001
结果摘要：<各步骤结果汇总>
产物位置：<工作目录路径>
审查结论：<通过 / 不通过 / 未明确>
附件：<文件名列表或 review.zip（大小），或 无>
备注：<会话/项目/附件等补充说明>
```

---

## 手动发 DISPATCH 的完整示例（无需 Muse 即可跑通）

如果你没有部署外部调度端 Muse，可以直接用自己的 Gmail 给自己发一封邮件来触发 Relay Harness。

1. **收件人（To）**：填你配置在 `gmail_account` 里的**同一个 Gmail 邮箱**（发给自己即可）。
2. **主题（Subject）**：

```text
[HARNESS] T001 DISPATCH
```

3. **正文（Body）**（最小可用示例，直接复制修改即可；若你只配了 GPT 或 DeepSeek，把 `Gemini` 换成你已配好的 Agent）：

```text
任务编号：T001
会话：首次连通测试
执行方式：串行
任务：验证 Relay Harness 邮件派发与 DONE 回执闭环
步骤：
1. Gemini：不要修改任何项目文件，只回复一行包含“HELLO_RELAY_HARNESS”的确认信息，并说明当前工作目录路径。
要求：仅做只读确认，保持简洁
返回：确认信息与当前工作目录
检查点：+10m / +25m / +45m / +75m / +120m
```

---

## 最小可用验证步骤（端到端跑通检查）

按上面步骤完成环境准备与配置后，按顺序执行以下 5 步即可验证整条链路：

1. **确认 CLI 登录态**：在终端分别测试你已配置的 CLI 能正常返回（例如 `agy --version`、`codex --version`、`claude --version`）。
2. **启动桌面端**：运行 `src-tauri\target\release\harness.exe`，打开主界面后先确认右上角「设置」中已保存 `gmail_account` 与 16 位 `gmail_app_password`，顶部/状态栏显示 `监听中（每 30 秒轮询 <你的邮箱>）`。
3. **发送测试 DISPATCH**：用你的 Gmail 向自己发送上一节的 `[HARNESS] T001 DISPATCH` 邮件。
4. **观察本地执行**：等待最多一个轮询周期（默认 30 秒），桌面端侧边栏应自动出现会话 **「首次连通测试」**，聊天区可见 Muse 派发消息与本地 Agent 的实时执行过程及回复。
5. **查收 DONE 邮件**：执行完成后几秒内，你的 Gmail 收件箱（或已发送）会收到主题为 **`[HARNESS] T001 DONE`** 的回执邮件，正文包含 `任务编号：T001` 与 `HELLO_RELAY_HARNESS` 摘要。**看到这封 DONE 邮件即说明完整闭环已跑通。**

---

## 安全与已知限制

1. **执行队列在内存中**：各会话正在排队的待执行任务仅存放在进程内存中，强杀进程或意外退出会丢失尚未开始的排队任务。
2. **DONE 投递是至多一次（at-most-once），不是精确一次（exactly-once）**：程序通过原子落盘标记（`done_sent/`）与重试前 IMAP 核查尽力防止重复发信；若遇到永久性 SMTP 5xx 拒收或 IMAP 核查失败，会中止重试并标记失败，需人工核查。
3. **执行权限是全局的，不是分项目的**：`完全控制` / `请求申请` 作用于所有会话与项目，切换后立即全局生效。
4. **合规使用边界**：请勿将本工具及所接入的 Agent 用于绕过任何平台风控、反爬、验证码或安全访问控制。
5. **凭证安全**：切勿将 `harness.config.json`、`harness.state.json` 或包含真实密码/API Key 的文件提交到 Git 仓库。

---

## License

本项目采用 [MIT License](LICENSE) 开源。
