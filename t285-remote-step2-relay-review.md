# T285 手机远程连接第 2 步复核

## 提示词要求的

~~~json
{"verdict":"通过","reason":"未通过 ES256 验签的请求未进入对象。换代和进程重启后旧桌面票被拒，桌面需重新登记手机槽位。双端在同一 Room 完成合成回声，离线和失效通道没有补投，原局域网回归通过。结论限本地第 2 步。"}
~~~

2026-12-18，复核基线为 Git 0378606b68b19d2d923642bd8505428ac69d3cb0。对照 D:\harness\t283-remote-connection-plan.md 第 3.1、4、6、7 节和 D:\harness\t284-remote-step1-transport-split-review.md，独立查看工作树、运行组件测试和回环，未以执行报告代替验证。

### 接入和传输

| 核对项 | 本轮证据 |
|---|---|
| 未授权不能入房 | D:\harness\relay\worker.ts 先校验固定入口和 Upgrade，再用部署公钥验证固定 ES256 头、签名、版本、域名、房间、角色、jti、时限和代次。D:\harness\relay\worker.test.mjs 的命名空间调用记录显示坏票、未知角色、改算法、附查询均未触发对象查找。实际 WSS 中无票、异钥、错误版本、错误受众、跨房、过期及超长桌面票均返回 401，合法票未登记或错误 jti 返回 403，重复占用同一槽返回 409 |
| 同一对象 | D:\harness\relay\wrangler.jsonc 绑定一个 SQLite Room 类。Worker 始终向 ROOM.idFromName 传入配置值。三种角色解析出的名字相同，客户端 Cookie 和伪造路由头均未透传。实际回环的候选和设备各获独立通道，桌面逐一收到对应 OPEN。手机发出的 42 字节探测经桌面原样回送。跨通道发包的候选被关闭，设备槽不被顶替 |
| 重连和进程重启 | D:\harness\src-tauri\src\mobile_access\relay_tests.rs 以连接号 2 接替 1，原两端被关闭，旧票不能抢回。主动断开后手机收到离线拒绝。停止本次 Wrangler 再以相同配置启动，手机先收到离线拒绝，桌面重用 2 仍为 409。新连接号 3 上线后，原手机票先返回 403，重新登记并收到 ACK 后才完成 Kotlin 回声 |
| 不缓存、离线不代收 | 数据仅接受 v2 的 HPR2 加 16 字节随机数。无桌面时在创建 WebSocketPair 前即拒绝，无队列、周期回调和业务路由。向旧通道发探测后重建手机通道，250 ms 内没有旧回复。另以 Node 的 DatabaseSync 只读检查 Wrangler 本轮 DO 文件，框架表为 __miniflare_do_name，键值表 _cf_KV 仅有 generation，值 4 字节。该数字用于拒绝桌面票重放。原连接附件无消息体，断开后重新登记 |
| 休眠恢复 | 逐事件从 getWebSockets 和 deserializeAttachment 重建映射，核对桌面代次、槽位、截止时间及手机通道。以新建 Room 和结构化克隆附件重建双向转发，过期、旧代次、桌面退出及异常帧均未转发。另在 Node 内固定时间并逐帧重建 Room，模拟第 61 秒同秒发 33 帧，桌面收 32 帧，发送方因限速关闭。第 121 秒触发事件时原候选槽已清，桌面仍在线。此项为对象重建模拟，未测云上休眠与计费 |

### 本地边界、代理和旧路径

- D:\harness\src-tauri\src\mobile_access\relay_tests.rs 启动 wrangler dev --local，将服务和调试入口限定在 127.0.0.1。测试进程使用环境白名单，禁用远端绑定、元数据获取、日志和指标，测试目录存在环境配置文件时拒绝启动。Rust 测试在回环终止 TLS 后把字节流转给本机 Wrangler。签名键和 TLS 身份在内存生成，给 JVM 的临时票和测试证书走标准输入。两个客户端都要求受信任证书，替换信任锚会在 Upgrade 前失败。未接业务状态写入、模型、邮件、真实身份或内层配对。
- D:\harness\src-tauri\src\mobile_access\relay.rs 检查已确认的 WSS 入口，直连使用已检查的 DNS 结果，系统代理和显式 HTTP CONNECT 均走代理分支。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RelayLink.kt 使用手机 ProxySelector 和系统默认套接字，不跟随重定向，不回退重试。D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\RelayLinkTest.kt 仅在测试源码中给出回环地址和临时信任锚，复用了正式探测帧处理逻辑。实测包括直连回环与模拟代理，未做系统代理实网、VPN、真机、公网或时延达标验收。
- 对 D:\harness\src-tauri\src\mobile_access\mod.rs 去掉新增的一行模块声明，再与基线逐行比较，结果一致。监听仍绑定所选地址和 38473。旧 HTTPS 服务、测试、设备存储、协议、队列、Android 旧链接和插件、手机界面相对基线均无差异。原回环配对、拒绝错误证书、换票、条件读取、解绑和 Windows 恢复身份测试均通过。旧局域网路径保持不变。

### 复核命令和结果

~~~powershell
node --experimental-strip-types D:\harness\relay\worker.test.mjs
java -cp $env:RELAY_TEST_CP org.junit.runner.JUnitCore com.harness.mobile.ConnectionAuthTest com.harness.mobile.TaskRouteTest com.harness.mobile.RelayLinkTest
cargo test --manifest-path D:\harness\src-tauri\Cargo.toml --locked --offline --no-default-features --lib mobile
cargo test --manifest-path D:\harness\src-tauri\Cargo.toml --locked --offline --no-default-features --lib mobile_access::relay::tests::local_wss -- --ignored --nocapture
~~~

Node 4 项、JUnit 15 项均通过。Rust 71 项通过，0 失败，1 项需显式启动的本地测试另行复跑通过。Rust 构建提示已有 imap-proto v0.10.2 将来版本兼容性警告。RELAY_TEST_CP 使用 D:\harness\src-tauri\target\relay-jvm 的本次编译类及本机 Gradle 缓存的 Kotlin 标准库、OkHttp、Okio、JUnit 和 Hamcrest。WRANGLER_CLI 指向 C:\Users\22364\AppData\Local\npm-cache\_npx\51a813340f790e87\node_modules\wrangler\wrangler-dist\cli.js。首次在受限权限下运行闭环，esbuild 子进程启动报 EPERM。经授权重跑相同测试，无需改动断言。rustfmt --edition 2021 --check D:\harness\src-tauri\src\mobile_access\relay.rs 通过。

### 复核发现和修订验证

1. 初版 CONNECT 解析要求整个读取缓冲以空行结束，代理把 407 与正文一起送达时会继续等待。现改为寻找首个头部结束标记、按首行解析。复跑普通 407 和新增的含正文 407，均识别为代理认证失败，没有退回直连。
2. 初版依赖 HTTP 失败响应的完整正文识别桌面离线。本机 tungstenite 0.29.0 对非 101 的响应只保留读取头部时一同到达的剩余字节。现双端检查 503 和固定 Relay-Error 响应头。复跑同一进程重启场景，Kotlin 先回报 DESKTOP_OFFLINE、HTTP 503，耗时 484 ms。完成重新登记后回报 ECHO，耗时 412 ms，探测往返 31 ms。这是一次回环样本。

复核所用 D:\harness\relay\worker.ts、D:\harness\src-tauri\src\mobile_access\relay.rs、D:\harness\src-tauri\src\mobile_access\relay_tests.rs 和 D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RelayLink.kt 的工作树 SHA-256 前 16 位依次为 E15395CE7FDAA06D、CBA3B7F0C5A8F318、BB023764CCB4AD86、E0B03ACC8E8B28D8。

### 边界和偏离

本轮只编写 D:\harness\t285-remote-step2-relay-review.md。未改源码、测试、历史报告和既有 D:\harness\AGENTS.md 修改，未清表。审查与执行分属不同 GPT 会话，未取得跨模型独立批准。难度建议 high，执行目标 xhigh，审查目标 max。实际模型和实际生效档位均为执行端未提供。

## agent 自己加的

无。
