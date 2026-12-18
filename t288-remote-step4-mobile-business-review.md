# T288 手机远程业务第 4 步审查

## 提示词要求的

~~~json
{"verdict":"通过","reason":"本地复测先通过只读、权限和回执检查，再逐项验证写操作。任务与配置均能按原键找回回执，丢响应后未重复执行。降权、撤销、停用能阻止旧请求和旧认领，旧局域网回归通过。结论限第 4 步本地实现。"}
~~~

2026-12-18。审查基线为 6d329841090d66e7808b27d9805691e71d855ea4。审查时实现尚未提交，核对了工作区内 21 份已跟踪源码差异和新增的 D:\harness\src-tauri\src\mobile_access\remote_business_tests.rs。排除 D:\harness\AGENTS.md 的原有差异、历史报告和生成物。按 D:\harness\t283-remote-connection-plan.md 第 77–100、114、160、164 行及 T284 至 T287 执行与审查记录核对。T285 分协议代理问题以 T286 修复及复审结果为准。

这是同类 GPT 分会话复核。审查会话独立读代码并复跑测试，不构成跨模型独立批准。难度建议 high，本轮执行与审查目标均为 xhigh。实际执行模型、实际生效档位均为执行端未提供。

### 验证顺序和证据

1. 先运行 7 项，覆盖只读对照、分页、原权限回执、短令牌过期与限频、降权撤销、待发回复、版本拒绝及未激活设备拒绝。全部通过后再跑写操作。只读回执对照预置合成数据，无需先派发真实任务。
2. 依次单独运行派发、暂停、继续、接手、账号修改、模型保存、用量刷新、过期写入与解绑。再核对桌面重拨、回执归属、撤权后认领、状态码、保存失败。合计 13 项全部通过。
3. 复跑 Rust 手机相关用例 106 项、JVM 19 项，合计 **125 项通过，0 失败**。前两组已包含在 106 项中。重用执行方既有产物，未重新编译。Rust 测试程序为 D:\harness\src-tauri\target\debug\build\harness\0451217b166baae4\out\harness_lib-0451217b166baae4.exe，SHA-256 前 16 位为 1F079D504810BF9B。将程序路径赋给 `$t` 后，运行 `& $t mobile --quiet --skip 'mobile_access::relay::tests::local_'`。JVM 使用 D:\harness\src-tauri\target\relay-jvm 及 D:\harness\t287-remote-step3-inner-tls-approval.md 第 99–106 行的缓存类路径，通过 JUnitCore 运行 ConnectionAuthTest、TaskRouteTest、RelayLinkTest。
4. **执行方提供的补充结果**为两项本地回环通过，0 失败，299 项过滤，耗时 134.55 秒。审查方核对了 D:\harness\src-tauri\target\debug\harness_lib.dll 的 SHA-256 前 16 位 C2540E191C36DEFC，以及 D:\harness\src-tauri\src\mobile_access\relay_tests.rs 第 610–786 行和 D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\RelayLinkTest.kt 第 106–164 行的断言。覆盖第 61、121 秒桌面在线与未批码到期、只读查看和拒写、候选保存失败、账号读取、分片派发、回执和同键重试仅入队一次，以及中继重启与离线 503。审查会话未另起 Wrangler，这两项未计入 125 项。

本次为中断续跑。可以证实上述复测顺序和各项写入的授权条件。现有 Git 历史与工作区无法还原中断前第一次编码启用各项写入的时点。

### 只读、权限与回执

- D:\harness\src-tauri\src\mobile_protocol.rs 第 362–496 行只接收类型化查询。D:\harness\src-tauri\src\mobile_access\server.rs 第 843–949、1046–1071 行由枚举重建路径和头，调用原 Axum 路由。D:\harness\src-tauri\src\remote_tls\phone.rs 第 205–253、430–495 行先核对实例、设备回执范围和业务版本，只有读请求能在 401 后换票再读一次。
- 新增业务测试第 124–297 行用同一合成状态、不同连接凭据，对照任务列表、详情、结果、目录、账号、模型与两类回执。返回数据一致。三种任务读取的 ETag 一致，再读返回 304。筛选分页为 30 条加 1 条，中文结果按 4096 字继续翻页，再取文件清单，私有标记未返回。限频后读请求与重连换票均得到 429 和 60 秒等待。
- 只授 view 可以查看任务。目录、任务控制和任务回执另需 tasks，账号、模型、用量与配置回执另需 accounts。交叉授权不能替代，缺 view 也拒绝。D:\harness\src-tauri\src\mobile_access\server.rs 第 323–361 行先按设备和键定位，再按原回执类型复核权限。换设备查询同一键得到 404，权限不足查已有回执得到 403。
- D:\harness\src-tauri\src\mobile_access\remote_tests.rs 第 287–384 行逐项拒绝未激活候选的 17 种请求。D:\harness\src-tauri\src\mobile_access\remote.rs 第 53–126、619–783、1092–1156 行核对已登记路由、活动设备、权限、短令牌、会话和期限。降权持久化后清空原路由，撤销移除绑定，均清理旧连接。分片发送前再次核对。新增业务测试第 300–346、770–883 行验证旧连接读、未发送回复、待处理写入及旧队列认领被拦截。仅重拨传输时，已受理任务仍可认领一次。

### 写操作逐项核对

D:\harness\src-tauri\src\mobile_access\remote_business_tests.rs 第 385–430 行的共用断言先验证只读、错误授权和缺 view 均被拒绝且没有写入回执。随后授予对应权限，丢弃响应，重新登录查原回执，同键同内容取回相同结果，单改正文空格即拒绝且原回执保持不变。用量刷新与解绑有各自的检查。

| 操作 | 核对结果 | 新增业务测试行号 |
|---|---|---|
| 派发 | 65,536 字节受理，超 1 字节返回 413。202 只标为已受理。重试只产生一个队列项，首次认领后回执变为 done，二次认领失败。 | 433–465、507–541 |
| 暂停 | 旧修订返回 412，原键重试保持拒绝。有效请求落到已暂停，原队列无法再认领。 | 483–541 |
| 继续、接手 | 两个用例分别从已暂停状态提交，原队列失效，新队列各认领一次，再查回执为 done。 | 543–570 |
| 账号 | 上移、下移、停用、确认停用最后账号、启用分别核对回执与顺序或启用状态。未确认、旧修订均拒绝。首次登记失败未改配置，已修改后回执保存失败保留 uncertain，同键重试未再移动。 | 572–649 |
| 模型 | 有权时保存后核对档位及修订。旧修订连续提交仍拒绝，合成配置文件字节未再变化。 | 651–689 |
| 用量刷新 | Codex 和 Gemini 各拒绝缺权限请求。丢响应后原键查到完成，同键重试未新增查询。新键短时刷新返回 429，等待 15 秒。测试回调每类只记录一次。 | 691–732 |
| 解绑 | 过期写入及解绑没有自动重发。有效解绑产生 204，响应丢失后旧连接重放被关闭，设备未恢复。 | 734–768，另见原撤权用例 |

任务去重和保存仍走 D:\harness\src-tauri\src\runner\mobile.rs 第 844–903、978–1069 行，队列拿到会话锁后复核授权和持久状态。配置走 D:\harness\src-tauri\src\mobile_access\server.rs 第 506–696 行，先保存操作意图，再变更配置或发起刷新。原键查重先于配置变更。

### 手机端和旧路径

D:\harness\src\mobile\Control.tsx 与 D:\harness\src\mobile\AccountScreen.tsx 按实例和设备区分未决键，提交前先保存键和目标。失联后查询回执，404 保留未决状态。远程手动重试依赖内存中的原内容、修订和原键。若退出页面或进程导致正文丢失，手机会继续核对，原操作无法直接重试。D:\harness\src\mobile\TaskScreen.tsx 在远程校验前禁写，失联清除显示数据。此处为源码核对，未操作真机。

D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\ConnectionPlugin.kt 第 174–227 行按已保存版本分流，v2 成功即返回，异常进入错误处理。D:\harness\src-tauri\src\mobile_access\mod.rs 第 218–225 行和 D:\harness\src-tauri\src\mobile_access\remote.rs 第 933–945 行互斥开启，未发现远程失败自动切至局域网。Git 对比确认原 Android 命令白名单、TaskRoute、DesktopLink 和队列实现未改。旧 HTTPS 配对、拒绝不可信证书、换票、解绑、失效与内存路由回归通过。

结论限本地合成业务、原测试和代码审查。未使用真实账号、模型或邮件执行结果作证据，未做公网、真机或发布验收。

## agent 自己加的

无。
