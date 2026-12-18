# T286 手机远程连接第 2 步代理修复复核

## 提示词要求的

~~~json
{"verdict":"通过","reason":"旧版分协议配置返回 Ok(None) 的问题已复现。修复后实际只向 HTTPS 对应的监听端发送 CONNECT，7 组无效配置均报代理错误且没有拨号。例外、407 及桌面和手机代理失败计时回归通过。"}
~~~

2026-12-18。依据 D:\harness\t285-remote-step2-relay-review.md 的阻断项和复验条件、D:\harness\t285-remote-step2-relay.md 及 D:\harness\t283-remote-connection-plan.md 第 51–52、158 行。Git 历史中 6a08f1a 引入中继，48656e8 记录上次不通过。此次对照基线 `48656e8fac3cc1ebaec49662af5d68125d0e7e0f` 审查工作树，结论仅覆盖以下第 2 步变更。

| 被审文件 | 工作树 Git blob |
|---|---|
| D:\harness\src-tauri\Cargo.toml | `785945b739aef4a6bc4c7bc2b6e2a68956afa213` |
| D:\harness\src-tauri\Cargo.lock | `d5477006af66907a962501a6dd103f8ad8f223b3` |
| D:\harness\src-tauri\src\mobile_access\relay.rs | `5d8ad7f4ad9f0f45a513b6815873adb499e91744` |
| D:\harness\src-tauri\src\mobile_access\relay_tests.rs | `21da37ec576ad4afe8c76d7d53fef6141ee25882` |
| D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RelayLink.kt | `67de945cabd81746e8cc1e6f94333eaa12ed8500` |
| D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\RelayLinkTest.kt | `f056723dacdb539ae6bae7a0b6ca843cf0804c84` |

### 复现旧结果并对照修复

从 Git 基线和工作树提取 `Endpoint::proxy`，将旧方法改名以便并排调用。用原工程编译依赖通过标准输入交给 rustc，补齐外层实现块后运行。测量进程内向 HTTP_PROXY 和 HTTPS_PROXY 传相同值，ALL_PROXY 置空，NO_PROXY 设为 excluded.invalid。目标为 relay.probe.invalid。此组只调用代理选择方法。

| 输入 | 基线 | 本次 |
|---|---|---|
| `127.0.0.1:8123` | 127.0.0.1:8123 | 127.0.0.1:8123 |
| `http=127.0.0.1:8122;https=127.0.0.1:8123` | `Ok(None)` | 127.0.0.1:8123 |
| `https=127.0.0.1:8123` | 主机名含 `https=` | 127.0.0.1:8123 |
| `http=127.0.0.1:8122;https=127.0.0.1:bad` | `Ok(None)` | `Err(Proxy)` |
| `HTTPS=http://[::1]:8123/;http=127.0.0.1:8122` | `Ok(None)` | 主机 ::1，端口 8123 |

D:\harness\src-tauri\src\mobile_access\relay.rs 第 159–280、362–437 行中，Windows 优先取 HTTPS_PROXY，再取已启用的手动 ProxyServer，最后取 ALL_PROXY。选择、连接和 CONNECT 任一失败都直接返回错误。缺少 HTTPS 项、重复指定 HTTPS 项或使用不支持的代理协议会报错。只配置 HTTP 项时也会报错。例外命中或没有配置时允许直连。

另以进程内模拟值替代注册表读取接口，保留选址方法，令 ProxyEnable 为 1，移除 HTTPS_PROXY 和 NO_PROXY，保留 ALL_PROXY 作为错误兜底。分协议 ProxyServer 选中 8123。模拟注册表缺少整个 ProxyServer 值，或 HTTPS 项明确写入无效端口 `:bad` 时，均返回 `Err(Proxy)`。代码第 254–255 行允许有效主机省略端口，默认使用 80。设置 HTTPS_PROXY 后优先选中 8125。ProxyOverride 的 `*.probe.invalid`、`<local>;RELAY.PROBE.INVALID:443`、`*` 命中，`*.relay.probe.invalid`、`relay.probe.invalid:444`、`probe.invalid` 未命中。没有改动真实注册表或全局代理环境。

### 实际拨号复核

用 PowerShell 另开 4 个 127.0.0.1 监听端。HTTP、HTTPS、模拟直连目标和 ALL_PROXY 分别绑定 4950、4951、4953、4954。启动原库测试程序的 `windows_system_proxy_dials_only_the_selected_listener` 子进程分支，逐组设置 HTTPS_PROXY、NO_PROXY、RELAY_TEST_DEST、RELAY_TEST_PEER 和 RELAY_TEST_CASE。父进程独立检查每个监听端，子进程退出后再检查待接连接。13 组均通过。

| 配置和应答 | 组数 | 监听及返回结果 |
|---|---:|---|
| 单地址、HTTP/HTTPS 分设、只设 HTTPS、混合大小写加空格及尾分号 | 4 | 每组仅 4951 收到一次连接。逐行核对 `CONNECT relay.probe.invalid:443 HTTP/1.1`、`Host: relay.probe.invalid:443` 和空行，回复 200 后对端地址断言通过 |
| 分协议，延迟 65 毫秒后同包返回 407 和正文 | 1 | 仅 4951 收到 CONNECT，返回 ProxyAuth，耗时断言通过，无后续直连 |
| 分协议，NO_PROXY 为 `other.invalid,probe.invalid` | 1 | 仅 4953 收到一次连接，子进程确认对端为模拟直连目标 |
| 坏端口、空 HTTPS 值、重复 HTTPS、HTTPS 代理协议、只有 HTTP 项、端口 65536、SOCKS5 | 7 | 每组均返回 Proxy，4 个监听端均无连接 |

### 回归和耗时

~~~powershell
cargo test --manifest-path D:\harness\src-tauri\Cargo.toml --locked --offline --no-default-features --lib mobile_access::relay::tests::windows
git -C D:\harness diff --check 48656e8 -- src-tauri
~~~

- Windows 两项测试通过，包括 D:\harness\src-tauri\src\mobile_access\relay_tests.rs 第 70–225 行的解析、例外和 6 个子进程场景。另直接运行原测试程序的 `required_proxy_never_falls_back_on_407` 与 `proxy_auth_with_same_packet_body`，两项均通过。Git 空白检查通过。保留 imap-proto 0.10.2 既有兼容性警告和 Git 换行提示。
- D:\harness\src-tauri\src\mobile_access\relay.rs 第 514–542 行从连接尝试开始计时，失败返回阶段及经过时间，包含选址、拨号、握手和超时路径。407 回归延迟 25 毫秒，断言至少 10 毫秒。额外的 65 毫秒延迟场景复用了该断言。未将进程总时长当作内部耗时。
- 用原工程 JVM 编译结果运行 JUnitCore 的 `com.harness.mobile.RelayLinkTest`，3 项通过。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RelayLink.kt 第 36–64、83–92 行在选择代理前启动单调时钟，异常和后续探测共用起点。D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\RelayLinkTest.kt 第 23–40 行在选择器等待 25 毫秒后抛错，验证 PROXY 和至少 10 毫秒，最后恢复选择器。

上述时间表示到失败时的累计耗时。未逐项注入 DNS、TLS、Upgrade 等所有失败，也未测 Android 真机、VPN、真实 Windows 代理服务器或公网。完整 LAN、Worker 及双端 WSS 闭环由执行会话复跑，本会话未重复启动 Wrangler。未注册、部署、发布、安装或接入业务。

本轮难度建议 high，执行目标 xhigh，审查目标 max。实际执行模型、实际生效档位均为执行端未提供。本次由单独 GPT 会话复核，未取得跨模型独立批准。仅写本报告，测量二进制位于 D:\harness\src-tauri\target\relay-jvm，由执行会话统一清理。

### 偏离

无。

## agent 自己加的

无。
