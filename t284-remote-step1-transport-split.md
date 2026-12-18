# T284 手机远程连接第 1 步执行报告

## 提示词要求的

2026-12-18，基线为 Git `29a767f84eb9924610d0815b93fe7bcc3e8d18dd`。交接依据为 `D:\harness\t283-remote-connection-plan.md` 第 4 节、第 5.1 节及第 157 行，和 `D:\harness\t283-remote-connection-plan-review.md` 第三、六节。

**旧局域网入口行为保持不变。** 相关 Rust 测试最终 68 项通过，0 失败。无 TCP 监听、无监听停止句柄时，内存请求可以完成一次票配对、换票、条件读取、任务受理、断线后查回执、实际认领检查和解绑。审查结论为通过，范围限第 1 步。

### 文件和实现

| 绝对路径 | 本次改动 |
|---|---|
| `D:\harness\src-tauri\src\mobile_access\mod.rs` | 用 ServiceEpoch 和启用状态管理业务生命周期。局域网监听停止句柄只管理旧传输和旧二维码等入口条件。启用时创建共享路由，停用时推进代次并清票、待批项和短令牌 |
| `D:\harness\src-tauri\src\mobile_access\server.rs` | 旧 HTTPS 和进程内通道复用同一组路由、限流中间件和处理器。服务端注入可信上下文。请求校验两种代次，认领和已受理的用量刷新按服务代次复核设备、期限及权限。重连清待批和短令牌，保留限流窗口和已受理回执 |
| `D:\harness\src-tauri\src\mobile_protocol.rs` | 保留业务主版本 1，新增传输版本 2 的类型、桌面帧编解码和固定字节向量。外层 22 字节头，控制体 1 KiB、数据片段 16 KiB。内层按大端余长和元数据长度解析，元数据最多 4096 字节，正文最多 524288 字节，整帧最多 528390 字节 |
| `D:\harness\src-tauri\src\runner\mobile.rs` | 抽出取得会话锁后的 claim_queued，生产队列与内存测试走同一授权、准入、修订、回执状态和保存检查。队列只携带服务代次 |
| `D:\harness\src-tauri\src\mobile_access\server_tests.rs` | 保留旧 HTTPS 回环及身份恢复断言，补 8 项无监听测试。使用原工程合成身份、任务、空账号样例和内存保存回调，捕获排队任务后调用实际认领逻辑，无模型执行 |
| `D:\harness\t284-remote-step1-transport-split.md` | 本执行报告 |
| `D:\harness\t284-remote-step1-transport-split-review.md` | 独立 GPT 审查会话编写的复审报告 |

### 验收证据

- 与基线比对，旧地址选择、端口 38473、证书、二维码、设备存储与启动恢复路径保留。原 17 个路由模板、18 个方法与路径组合不变。原 HTTPS 回环用真实 TCP 和 TLS 验证配对、拒绝错误证书、读写、限流及解绑。Windows 身份恢复测试验证重开后旧设备凭据可换票，旧短令牌失效。
- 无监听测试以合成一次票调用原配对路由并批准，复用既有业务身份。v2 的 REQ 限定 17 个换票与业务操作，按枚举重建方法及相对路径，查询参数独立编码。只接收 Authorization、If-None-Match、If-Match 和 Idempotency-Key，业务写操作须显式携带 `protocol_major=1`。未开放通用 HTTP 转发，也没有新增远程配对入口。
- 读请求验证 401、200、ETag 和 304。每分钟第 7 次配对及第 91 次总请求返回 429 和 60 秒等待提示，重连不能重置。用量刷新复用原权限、回执和 15 秒限频。相同设备与键重试复用原回执，正文只多一个空格也返回 409。缺少必要修订返回 412。
- 同一个已受理任务切换连接后只能认领一次。降权、撤销、设备过期、替换、服务关闭再启用都会阻止旧认领。旧连接发包、重连、取回包和迟到的配对确认均被拒绝。旧操作释放资源时不会误释放新连接的同名请求。
- 两项帧测试验证固定外层数据及错误帧、内层 REQ 和 RES、非文本正文、截断、错误版本、未知类型、重复字段、位置数组与长度上限。内存路由测试覆盖请求 2048 / 65536 / 16384 字节限制，响应 8192 / 524288 字节限制，拒绝任意地址、越界路径、头注入、跳序及重复在途标识。
- 初审时 67 项通过。根据复核，交付未发回复前增加设备、期限与权限检查，主动解绑仍返回 204。将 8 个在途请求和 1 MiB 缓冲的检查提前至进入路由前，按响应上限预留，容量不足时不执行业务也不消费序号，释放后同序号可重试。另强化 JSON 对象校验并补回归。复审独立重跑 68 项通过。

### 命令与结果

```powershell
cargo test --manifest-path 'D:\harness\src-tauri\Cargo.toml' --locked --no-default-features --lib mobile
cargo test --manifest-path 'D:\harness\src-tauri\Cargo.toml' --locked --no-default-features --lib mobile_protocol
cargo test --manifest-path 'D:\harness\src-tauri\Cargo.toml' --locked --no-default-features --lib mobile_access::server::tests::memory
```

第一条改动前 58 项通过，最终复跑 68 项通过、0 失败、0 忽略、193 项过滤。后两条为开发中分组验证，协议 4 项通过，首轮内存 4 项通过。最终 8 项内存测试全部包含在第一条中，不重复计数。使用开发配置运行相关库测试，无需构建前端资源。Cargo 提示已有依赖 imap-proto v0.10.2 的未来兼容性警告。五个源码文件的 `rustfmt --check --edition 2021 --config skip_children=true` 和 `git diff --check` 均通过。

### 清理、交付和范围

- 清理前核对四个指定绝对路径、Git 跟踪、进程与文件占用、链接和未归档附件。`D:\harness\src-tauri\target` 清理前 6,275,861,208 字节，清理后复测 3,259,259,926 字节，等于任务开始时体积。清理 4,347 个可再生产物，共 3,016,601,282 字节。跳过直接含硬链接的 19 个目录，保留原有 898 个文件，其中 215 个硬链接。残留位于 `D:\harness\src-tauri\target\debug`、`D:\harness\src-tauri\target\release` 和 `D:\harness\src-tauri\target` 下四个 Android ABI 的 release 目录。其余 `D:\harness\target`、`D:\harness\node_modules`、`D:\harness\dist` 清理前后均不存在。
- 仅提交表中 7 个文件。开始时 `D:\harness\AGENTS.md` 已修改，另有 39 份未跟踪历史报告（含 T283 两份），原样保留，不并入提交。全仓工作树仍有这些既有状态。
- 未改手机界面、旧绑定数据格式、依赖或版本，未做中继、内层 TLS、分阶段激活、注册、部署、发布、安装或真机升级。现阶段只处理内存中的完整明文帧，未接入公网收发。真机保留配对与识别新码、实际按序发送和跨网恢复留待对应步骤验收。
- 审查正文结论为通过。执行与审查使用不同 GPT 会话，未取得跨模型独立批准。建议 high，执行目标 xhigh，审查目标 max。实际执行模型和实际生效档位均为执行端未提供。

### 偏离

工作树全仓清零受上述既有修改和未跟踪文件限制。未处置这些任务外内容。实现范围无偏离。

## agent 自己加的

无。
