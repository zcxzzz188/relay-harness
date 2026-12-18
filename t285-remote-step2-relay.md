# T285 手机远程连接第 2 步执行报告

## 提示词要求的

**本机双端 WSS 闭环已跑通，旧局域网路径保持不变。** 独立 GPT 会话复核结论为通过，范围限本地第 2 步。Rust 常规测试 71 项、显式启动的本地闭环 1 项、Node 4 项、Kotlin/JVM 15 项通过。没有接入业务、生产身份、模型或邮件回调。

2026-12-18，Git 基线 0378606b68b19d2d923642bd8505428ac69d3cb0。依据 D:\harness\t283-remote-connection-plan.md 第 3.1、4、6 节和第 158 行、D:\harness\t283-remote-connection-plan-review.md 第三、六节及 D:\harness\t284-remote-step1-transport-split.md、D:\harness\t284-remote-step1-transport-split-review.md。难度建议 high，执行目标 xhigh，审查目标 max。实际执行模型和实际生效档位均为执行端未提供。执行与审查分属不同 GPT 会话，未取得跨模型独立批准。

### 范围与文件

| 方案文件 | 工作内容 |
|---|---|
| D:\harness\relay\worker.ts | 固定入口验票、单个房间、桌面登记与撤销、休眠恢复、独占槽位和仅限合成探测的转发 |
| D:\harness\relay\wrangler.jsonc | SQLite Room 绑定和迁移，默认回环开发地址，无远端绑定。未配置公钥、域名和房间时拒绝接入 |
| D:\harness\src-tauri\src\mobile_access\relay.rs | 内存 ES256 签票、系统信任链和主机名校验、直连与系统代理及显式 HTTP CONNECT、登记 ACK、Ping 和探测回声 |
| D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RelayLink.kt | 使用手机自身的 ProxySelector 与 OkHttp，禁止重定向、自动重试和压缩，验证 READY 与完整回声，返回失败阶段、耗时和探测 RTT |

以下增改是原工程编译和可复现验收所需。

| 绝对路径 | 原因 |
|---|---|
| D:\harness\src-tauri\src\mobile_access\mod.rs | 仅新增一行 mod relay，纳入原桌面模块，不启动远程服务 |
| D:\harness\src-tauri\Cargo.toml、D:\harness\src-tauri\Cargo.lock | 声明桌面端直接使用的 base64、ring、futures-util、rustls-native-certs、tokio-tungstenite 及 hyper-util 代理特性。锁文件只新增依赖引用及 tokio-tungstenite、tungstenite、sha1 三个包。WebSocket 握手所用 SHA-1 不用于签票 |
| D:\harness\src-tauri\src\mobile_access\relay_tests.rs | 原库内测试，限定测试编译的回环 TLS 入口、模拟代理、正式 Worker 启停与真实 WSS 断言 |
| D:\harness\relay\worker.test.mjs | 在 Node 内直接调用正式 Worker 和 Room，记录验票前后的对象查找，逐事件重建对象验证附件和失效分支 |
| D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\RelayLinkTest.kt | 原 Android 测试源码仅在 JVM 测试中提供固定回环解析和临时证书信任，并测试正式入口拒绝本地地址 |
| D:\harness\t285-remote-step2-relay.md、D:\harness\t285-remote-step2-relay-review.md | 本执行报告及独立复核报告 |

### 协议与本地证据

- 正式入口严格匹配已确认 DNS 主机、WSS 443 和 /relay/v2，直连使用检查过的解析结果。代理只向配置的主机请求隧道，失败不改直连。代理侧的远端 DNS 地址仍由代理控制。本地测试用 relay.probe.invalid，Rust 测试代码和 JVM 测试源码单独限定回环及临时信任锚，不向系统安装证书。
- 桌面用独立 P-256 签名键签发 ES256 路由票。固定版本、受众、房间、角色、随机 jti、签发时间、到期和代次。桌面票 60 秒只限制新建连接，候选最长 120 秒，设备按传入截止时间且不超过 90 天。本步以合成截止时间运行，正式设备有效期和持久身份不在此步接入。票只在外层 Upgrade 的 Authorization 头中使用。Worker 验签成功才按配置房间取 DO，丢弃原请求头。
- 沿用 T284 的 22 字节 v2 大端帧头。登记和 ACK 用尾字节为 1 或 2、其余全零的控制编号区分候选和设备。省略路由编号与截止时间即撤销。每次手机连接由 DO 生成随机 16 字节通道号。数据严格限定为 HPR2 加 16 字节随机数，整包 42 字节。每个连接每秒最多 32 个入站帧。其他数据、文本、错长、伪登记及跨通道帧均拒绝。
- 两端发起的 WSS 分别终止于测试代码的同一个回环 TLS 入口，逐字节转到 127.0.0.1 上的正式 Wrangler 本地 Worker 和 Room。这样 Wrangler 无需读取私钥文件。TLS 私钥和签票私钥都在内存生成。JVM 经标准输入取得测试证书和临时票，子进程环境采用白名单。未创建额外测试工程或测试数据库。Wrangler 自动产生的本地 DO 状态仅在本次进程重启验证中复用。
- 无票、异钥、错版本、受众、房间、过期和超期桌面票返回 401，未登记、错误 jti 返回 403，活跃槽重复占用或重放桌面代次返回 409。实测 Rust 桌面经回环 CONNECT、手机直连，两个手机槽的 OPEN 与 READY 分别同号，探测逐字节往返。Node 另外验证三种角色使用同一对象名，坏票不触发对象查找。
- 连接号 2 接替 1 后两端旧连接关闭，旧票不能抢占。向失效通道发送迟到回声，手机重连取到不同通道号，250 ms 内没有补发。桌面断开后禁止手机升级，不排离线队列。实际停止并重启 Wrangler，2 仍被拒，3 重新上线，登记前手机被拒，收到登记 ACK 后 Kotlin 才成功探测。末轮 Kotlin 离线结果 DESKTOP_OFFLINE，HTTP 503，327 ms。重新登记后 ECHO 总耗时 331 ms，单次回环 RTT 24 ms。不用于推断公网时延。
- DO 使用 [休眠套接字和序列化附件](https://developers.cloudflare.com/durable-objects/best-practices/websockets/)，每次事件重建活跃映射并核对槽位、代次和期限，过期槽位在下一事件清除。断开不保存槽位。[SQLite 同步 KV](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/) 仅写防重放的 generation 整数。复核只读取本轮 DO 文件，确认没有业务、消息或票据记录。对象重建测试和进程重启测试分别通过，未验证云端真实休眠与计费。
- 相对基线，旧 HTTPS 入口、38473 监听、业务路由、存储、队列、Android 旧连接与插件、手机界面无变动。原回环配对、错证拒绝、换票、条件读取、解绑、Windows 身份恢复及 T284 内存路由等测试通过。新模块无启动入口，不触发配对、业务或外部回调。

### 测试命令与结果

本机 Node 22.23.3、Wrangler 4.176.0、JDK 21、Kotlin 2.3.21。下列命令使用本机缓存，清理后先重编 JVM 类再运行闭环。

~~~powershell
$cache = "$env:USERPROFILE\.gradle\caches\modules-2\files-2.1"
$jars = @("kotlin-stdlib-2.3.21.jar","okhttp-4.12.0.jar","okio-jvm-3.6.0.jar","junit-4.13.2.jar","hamcrest-core-1.3.jar","kotlin-compiler-embeddable-2.3.21.jar","kotlin-script-runtime-2.3.21.jar","kotlin-reflect-2.3.21.jar","kotlin-daemon-embeddable-2.3.21.jar","kotlinx-coroutines-core-jvm-1.9.0.jar","annotations-13.0.jar")
$files = Get-ChildItem -LiteralPath $cache -File -Filter '*.jar' -Recurse | Where-Object { $_.Name -in $jars }
$cp = $files.FullName -join ';'
$out = 'D:\harness\src-tauri\target\relay-jvm'
$env:RELAY_TEST_CP = "$out;$cp"
$src = 'D:\harness\src-tauri\gen\android\app\src'
$files = foreach ($part in 'ConnectionAuth','TaskRoute','RelayLink') {
    "$src\main\java\com\harness\mobile\$part.kt"
    "$src\test\java\com\harness\mobile\$($part)Test.kt"
}
java -cp $cp org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect -jvm-target 1.8 -classpath $cp -d $out $files
if ($LASTEXITCODE) {exit $LASTEXITCODE}
java -cp $env:RELAY_TEST_CP org.junit.runner.JUnitCore com.harness.mobile.ConnectionAuthTest com.harness.mobile.TaskRouteTest com.harness.mobile.RelayLinkTest
$env:WRANGLER_CLI=(Get-Item "$env:LOCALAPPDATA\npm-cache\_npx\51a813340f790e87\node_modules\wrangler\wrangler-dist\cli.js").FullName;
cargo test --manifest-path D:\harness\src-tauri\Cargo.toml --locked --offline --no-default-features --lib mobile
cargo test --manifest-path D:\harness\src-tauri\Cargo.toml --locked --offline --no-default-features --lib mobile_access::relay::tests::local_wss -- --ignored --nocapture
node --experimental-strip-types D:\harness\relay\worker.test.mjs
$types = "$env:LOCALAPPDATA\npm-cache\_npx\51a813340f790e87\node_modules\@cloudflare\workers-types\index.d.ts"
node "$env:LOCALAPPDATA\npm-cache\_npx\a322a253dbd59f36\node_modules\typescript\bin\tsc" --noEmit --strict --skipLibCheck --target ES2022 --lib ES2022 --module ESNext $types D:\harness\relay\worker.ts
rustfmt --edition 2021 --check --config skip_children=true D:\harness\src-tauri\src\mobile_access\mod.rs D:\harness\src-tauri\src\mobile_access\relay.rs D:\harness\src-tauri\src\mobile_access\relay_tests.rs
git -C D:\harness diff --cached --check
~~~

| 检查 | 最终结果 |
|---|---|
| Cargo 手机库测试 | 71 通过，0 失败，1 项本地闭环单独启动，193 项过滤。已有 imap-proto v0.10.2 未来兼容性警告 |
| local_wss | 单独 1 通过，0 失败，包含模拟代理、换代、实际重启和 Kotlin 端离线与回声 |
| Node | 4 通过，0 失败。清理后复跑也为 4 通过 |
| Kotlin/JVM | 15 通过，0 失败，含原鉴权和路由 13 项以及入口和地址检查 2 项 |
| tsc、rustfmt、Git 空白检查 | 通过 |

### 失败记录、复核与偏离

- 本机最初缺 Wrangler 缓存，使用 npm exec 取得固定版工具。Cargo 首次无法解压缓存包，Node 在受限权限下启动 esbuild 和测试子进程报 EPERM，按权限流程获准后重跑。首次闭环命令缺少 WRANGLER_CLI，补齐环境路径重跑。未清表或放宽断言。
- 首轮实连中 OkHttp 提出压缩协商，协议检查拒绝。现由正式客户端在 Upgrade 前删除扩展请求，仍拒绝服务端返回压缩扩展。复核发现代理 407 带正文时会误判，已按首个头部结束标志和首行状态解析，补同包正文回归。另用 503 和固定 Relay-Error 响应头识别离线，避免依赖握手失败时可能不完整的正文。修订后执行和复核均重新跑通。
- **偏离记录**　首次启动 Wrangler 本地模式时，其 Miniflare 默认尝试获取 Request.cf 元数据，出现超时告警并生成工具缓存。已显式设置 CLOUDFLARE_CF_FETCH_ENABLED=false，禁用环境文件、指标和日志后重跑。此行为发生在本地开发工具启动期，未向公网中继发探测或发送正式凭据。没有注册账号、部署、公网试点、发布或安装应用。没有真机、运营商、系统代理实网或 VPN 验证。内层 TLS、真实配对和重连策略留在后续步骤。
- 审查正文结论为**通过**。未验签的请求不进入对象，换代与重启均拒绝旧票并要求重新登记，双端同房、无离线补投、旧局域网回归通过。完整依据见 D:\harness\t285-remote-step2-relay-review.md。

### 磁盘与提交边界

清理前核对绝对路径、Git 跟踪、重解析点、硬链接、进程和独占读占用、未归档发布附件。测试和独立复核完成后清理本轮可再生文件，复测如下。

| 绝对路径 | 清理前字节 | 清理后字节 | 结果 |
|---|---:|---:|---|
| D:\harness\src-tauri\target | 6,367,024,645 | 3,259,259,926 | 清理 4,450 个文件、3,107,764,719 字节。跳过直接含硬链接的 19 个目录，保留原有 898 个文件，其中 215 个硬链接，体积与任务开始时相同 |
| D:\harness\target、D:\harness\node_modules、D:\harness\dist | 0 | 0 | 均不存在 |
| D:\harness\relay\.wrangler | 5,542,216 | 0 | 完成重启与只读复核后清理本轮工具生成的 100 个缓存、运行状态和临时文件 |

残留位于 D:\harness\src-tauri\target\debug、D:\harness\src-tauri\target\release、D:\harness\src-tauri\target\aarch64-linux-android\release、D:\harness\src-tauri\target\armv7-linux-androideabi\release、D:\harness\src-tauri\target\i686-linux-android\release 和 D:\harness\src-tauri\target\x86_64-linux-android\release。

只提交表列的 10 个源码、配置、锁定和测试文件及两份 T285 报告。任务开始时 D:\harness\AGENTS.md 已修改，另有 39 份未跟踪历史报告，含 T283 两份。均原样保留，不并入提交。

## agent 自己加的

无。
