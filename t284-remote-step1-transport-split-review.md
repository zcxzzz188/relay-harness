# T284 手机远程连接第 1 步复审

## 提示词要求的

```json
{"verdict":"通过","reason":"独立复跑 68 项全部通过。旧 HTTPS 路由、请求体限制和接收循环与基线一致。无监听时可鉴权、限流、按原字节复用回执和认领。重连后旧通道失效，原任务仅认领一次。撤权、服务重启、异常帧和超限均有拒绝证据。结论限第 1 步。"}
```

2026-12-18，按 D:\harness\t283-remote-connection-plan.md 第 79–98、116、157 行和 D:\harness\t283-remote-connection-plan-review.md 第三、六节，独立核对 Git 29a767f84eb9924610d0815b93fe7bcc3e8d18dd 至 21e0be8b5a44ac4a85fc6d5c7755ba113f0253cf 的差异并复跑测试。该提交包含下列五个 Rust 文件、D:\harness\t284-remote-step1-transport-split.md 和 D:\harness\t284-remote-step1-transport-split-review.md。本轮只更新审查报告。

### 对已提交代码的独立核对

**旧局域网路径保持不变。** 从两次提交的 D:\harness\src-tauri\src\mobile_access\server.rs 提取 Router::new() 至限流层之前的声明，以及从 JoinSet::new() 开始的连接处理代码。两段文本分别计算 SHA-256，两版结果逐段相同，摘要前 16 位分别为 1EED7B7C415D1BC3 和 E6CD691E364242BB。另查限流层与处理器，原有 State 中的限流计数改由 Router 持有，服务和连接代次由服务端注入 Extension。旧监听存在时，内存通道的 admit 和 reconnect 均返回 409。回环测试用临时端口建立真实 TLS 连接，错误证书和错误主机名均被拒绝。生产端口 38473 由源码比对确认。

**断线与停用产生不同结果。** 内存测试先经原配对路由批准一次票，重复使用返回 401。传输 v2 从换票开始。任务获 202 后重连，旧通道换票返回 503，新通道沿用旧 Bearer 返回 401。重新换票能取回同一回执。原请求重试没有第二份队列任务，原任务第一次认领成功，第二次失败。关闭再启用时即使连接号又从 1 开始，旧服务请求仍返回 503，旧认领写回 rejected。生产代码在取得会话锁后调用与测试相同的 claim_queued，继续检查任务修订、准入、队列状态和保存结果。

**限流与缓冲分开验证。** 6 次无效配对后重连，第 7 次被限流，该次仍计入总数。再发 83 次未授权读取并重连，第 91 次总请求返回 429 和 60 秒等待提示。用量刷新另有 15 秒限频。在途或发送缓冲不足时，admit 在进入 Router 和推进接收序号前拒绝，释放容量后可以用原序号重试。

### 三处边界的复核

| 核对项 | 实现与测试证据 |
|---|---|
| 降权或撤销时已有待发回复 | D:\harness\src-tauri\src\mobile_access\server.rs 第 768–785、927–957、1002–1011 行在准入时保存设备和权限，在取回复时复核身份、期限及权限。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 777–808、816–884 行确认原 200 回复在降权后被拒为 403，撤销、替换、过期后为 401，主动解绑仍返回 204 |
| 满载时阻止业务提前受理 | D:\harness\src-tauri\src\mobile_access\server.rs 第 941–967、1012–1018 行在调用 Router 前按响应上限预留容量。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 680–742 行覆盖第 9 个在途请求、两个满页超过 1 MiB、释放后同序号重试、旧回复释放不影响新连接 |
| 元数据与嵌套字段的格式 | D:\harness\src-tauri\src\mobile_protocol.rs 第 183–214、303–319、617–683 行要求顶层、params 和 headers 使用对象。拒绝位置数组和重复字段，固定 REQ、RES 向量按原字节往返 |

### 基线与业务路径

- **旧局域网入口**。D:\harness\src-tauri\src\mobile_access\mod.rs 第 136–159、197–249、279–306 行保留原身份恢复、端口监听和旧二维码条件。D:\harness\src-tauri\src\mobile_access\server.rs 第 696–725、1022 行起与基线比对，17 个路由模板、18 个方法与路径组合、请求体限制及 HTTPS 连接处理保持一致。原 HTTPS 回环测试和 Windows 身份恢复测试通过。
- **无监听闭环**。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 446–611、816–884 行用内存存储启用服务，断言没有监听句柄且不能生成旧二维码。一次票通过进程内原配对路由提交并批准，之后用 v2 帧换票、读 meta、条件读取、派发、重连查回执和解绑。重连清令牌及旧待批项，旧连接不能请求、取回复或再重连。
- **共享限频和代次**。D:\harness\src-tauri\src\mobile_access\server.rs 第 17–63、88–116、612–620、651–725、898–925 行每次启用建立一个 Router 和限频窗口，重连只更新连接状态。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 943–973 行验证跨重连第 7 次配对、第 91 次总请求均返回 429，Retry-After 为 60 秒。
- **原始字节和队列认领**。D:\harness\src-tauri\src\runner\mobile.rs 第 844–903、978–1069 行沿用原始请求体摘要，取得会话锁后按服务代次和当前设备权限认领。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 816–941、974–1038 行覆盖任务及刷新同键同内容复用回执、只改空格返回 409、重连后已受理任务仅可认领一次。降权、撤销、过期、替换和服务重启均阻止认领，旧服务请求失效。
- **协议及上限**。D:\harness\src-tauri\src\mobile_protocol.rs 第 4–130、553–683 行保留业务主版本 1，传输版本 2。外层头 22 字节，控制体最大 1 KiB，数据片段最大 16 KiB。内层元数据最多 4096 字节，正文最多 524288 字节，含前缀最大 528390 字节。向量检查错误版本、类型、截断、长度不符、超限及不允许的字段。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 613–742 行另验路由和头限制、写入版本不符、请求 2048 / 65536 / 16384 字节及响应 8192 / 524288 字节边界。

### 复核命令和限制

```powershell
cargo test --manifest-path 'D:\harness\src-tauri\Cargo.toml' --locked --no-default-features --lib mobile
```

本轮退出码 0，68 项通过，0 失败，0 忽略，193 项过滤。8 项无监听测试和 2 项帧向量测试已计入。Cargo 提示 imap-proto v0.10.2 存在未来兼容性警告。git diff --check 29a767f 21e0be8 与五个文件的 rustfmt --edition 2021 --config skip_children=true --check 均返回 0。测试前后五个源码文件各自的 SHA-256 一致。未改测试或清表。

内存测试使用合成身份、模拟保存和队列回调，直接调用实际认领函数。会话锁等待顺序由源码核对，未启动模型任务。断线查回执在内存中已验证。回复序号在生成帧时分配，取出前仍会复核权限。实际网络发送顺序及拒发后如何处理序号空缺，留待接入传输时验证。本次未接入中继、内层 TLS 或分阶段激活，未做真机升级和扫码验证。未改手机界面，未注册账号、部署、发布或安装。

本次审查难度建议 high，执行目标 xhigh，审查目标 max。实际执行模型与实际生效档位均为执行端未提供。本轮 GPT 审查独立读代码并复跑测试，未取得跨模型独立批准。

### 清理与偏离

核对绝对路径、Git 跟踪、进程及文件占用、链接和未归档附件后，清理本轮生成的 4,347 个文件，共 2,987,108,444 字节。D:\harness\src-tauri\target 从 6,246,368,370 字节恢复至测试前的 3,259,259,926 字节。跳过直接含硬链接的 19 个目录，复测剩余 898 个文件，其中 215 个硬链接。残留位于以下目录。

- D:\harness\src-tauri\target\debug
- D:\harness\src-tauri\target\release
- D:\harness\src-tauri\target\aarch64-linux-android\release
- D:\harness\src-tauri\target\armv7-linux-androideabi\release
- D:\harness\src-tauri\target\i686-linux-android\release
- D:\harness\src-tauri\target\x86_64-linux-android\release

D:\harness\target、D:\harness\node_modules、D:\harness\dist 清理前后均不存在。

**偏离**　全仓工作树未清零。审查开始时 D:\harness\AGENTS.md 已修改，另有 39 份未跟踪报告，均原样保留，不纳入本次提交。审查范围无偏离。

## agent 自己加的

无。
