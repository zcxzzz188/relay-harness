# T285 手机远程连接第 2 步提交后复审

## 提示词要求的

~~~json
{"verdict":"不通过","reason":"本地双端 WSS、验票、重启重新登记、同一 Room、离线拒收及旧局域网回归通过。桌面系统代理遇到按协议分别指定的 HTTP 和 HTTPS 地址时返回 Ok(None)，会进入直连分支，违反 T283 第 52 行要求。"}
~~~

2026-12-18。复审对象为提交 6a08f1a1ba5fde86263ba80c573f3dce11020136，基线为 0378606b68b19d2d923642bd8505428ac69d3cb0。本次结论取代上一次本地复核结论。上一次验证了已选中代理后的 CONNECT 和 407 处理，遗漏了系统代理选择阶段。旧版报告可从被审提交查阅。

### 阻断项　Windows 分协议代理被当成直连

依据 D:\harness\t283-remote-connection-plan.md 第 51–54、158 行，要求代理时不得静默绕过。桌面端存在以下可复现的配置分支。

1. [微软的 Windows 代理说明](https://learn.microsoft.com/en-us/deployedge/configure-microsoft-edge-proxy-support)列出按协议分设的代理字段，[分协议配置示例](https://learn.microsoft.com/en-us/windows/win32/winhttp/netsh-exe-commands)展示用分号分隔的写法。检查 D:\harness\src-tauri\Cargo.lock 第 1996–1997 行锁定的 hyper-util 0.1.21。其 C:\Users\22364\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\hyper-util-0.1.21\src\client\proxy\matcher.rs 第 238–249、704–714 行显示，Windows 启用手动代理且无对应环境覆盖时，把 ProxyServer 整串赋给 HTTP 和 HTTPS。第 313–318、333 行起按单个 URI 解析。在没有 ALL_PROXY 兜底的情况下，解析失败会丢失代理选择。
2. 在原工程编译结果上先直接调用 Matcher 构造器，再原样提取 D:\harness\src-tauri\src\mobile_access\relay.rs 第 239–260 行的 Endpoint::proxy，调用其实际使用的 Matcher::from_system。两次结果一致。第二次仅在测量子进程内模拟系统读取后得到的同值字符串，排除例外列表和其他代理影响。没有改写 Windows 设置、发起 DNS 查询或对外拨号。

| 合成配置 | Endpoint::proxy 的实测返回 | 结果 |
|---|---|---|
| 127.0.0.1:8123 | Ok(Some(("127.0.0.1", 8123))) | 单地址正常 |
| `http=127.0.0.1:8122;https=127.0.0.1:8123` | `Ok(None)` | 丢失已指定的 HTTPS 代理 |
| https=127.0.0.1:8123 | Ok(Some(("https=127.0.0.1", 8123))) | 协议前缀被拼入主机名 |

**影响**　根据 D:\harness\src-tauri\src\mobile_access\relay.rs 第 247–249、262–268、294–309 行，Ok(None) 跳过 CONNECT，非测试构建继续解析中继主机并向 443 直连。实测到代理选择返回值，后续路径由源码确认。未对公网中继发起连接。D:\harness\src-tauri\src\mobile_access\relay_tests.rs 第 96–128、361–363 行直接提供 Proxy::Connect，因此两项 407 回归和回环连接都能通过。

**复验条件**　分协议配置应选中 HTTPS 对应的代理。确定要求代理却无法解析时应返回代理错误，不应尝试目标直连。回归需同时覆盖单地址、分协议、代理例外和 407，并核对实际选择的连接目标。

**诊断限制**　D:\harness\src-tauri\src\mobile_access\relay.rs 第 380–399 行只在连接成功时保留 connected_in，失败仅返回 Failure。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RelayLink.kt 第 40–45、80–90 行在选择代理后才开始计时，选择异常固定报 0 毫秒。不能据此宣称已覆盖方案第 52 行的全部失败耗时。

### 逐项复验

| 项目 | 本轮结果和证据 |
|---|---|
| 未授权入房 | D:\harness\relay\worker.ts 第 33–71、131–159 行先校验固定入口、ES256 签名、声明和有效期，再查配置的 ROOM_ID。Node 记录到坏票、未知角色、篡改算法和查询入口均未查对象，合法三角色查同名对象，转入对象的头仅 Upgrade 和 X-Route。真实 WSS 无票、错签、错版本、错域、跨房、过期、过长票返回 401。有效票未登记或 jti 不符返回 403，活跃槽重复接入返回 409。错信任锚在 TLS 阶段即失败 |
| 同一 DO 和双端回声 | D:\harness\relay\wrangler.jsonc 第 3–12 行绑定 SQLite Room。D:\harness\src-tauri\src\mobile_access\relay_tests.rs 第 310–392、417–431 行让桌面经回环 CONNECT 首次入房，两个手机槽的 READY 分别匹配桌面 OPEN，且通道号不同。设备的 42 字节探测逐字节往返，候选跨通道帧和撤销后接入被拒。重启后由 Kotlin/JVM 使用 OkHttp 连接同一 Worker，Rust 桌面回声。手机只接受原样的 HPR2 加 16 字节随机数 |
| 换代、重启与离线 | 同一测试第 394–431 行用 2 替换 1，旧桌面和手机均断开。向旧通道发迟到回声，新通道号不同，250 毫秒内无补发。实际停止并重启 Wrangler，手机先收到 DESKTOP_OFFLINE，HTTP 503，426 毫秒。旧代次 2 重放返回 409。新代次 3 上线后手机仍收 403，重新登记并收到 ACK 后 Kotlin 回声成功，总耗时 345 毫秒，往返 25 毫秒。只代表本次回环 |
| 不缓存、不代收 | D:\harness\relay\worker.ts 第 137–158、178–214 行在无桌面时直接拒绝升级，数据只转发到当前通道。拒绝文本、伪登记、错误版本和不合规数据。停机后用 Node 的 DatabaseSync 只读打开 D:\harness\relay\.wrangler\state\v3\do\harness-relay-Room 下唯一非元数据实例文件。表为 `__miniflare_do_name` 和 `_cf_KV`，唯一 KV 键 generation，值 4 字节，按 V8 反序列化为 3。未见消息、路由票或业务队列。另有 Wrangler 自身运行跟踪，未将其算为 DO 业务存储 |
| 休眠恢复模拟 | D:\harness\relay\worker.test.mjs 第 49–109 行按事件重建对象及克隆附件。另在内存固定时间，每个事件都新建 Room。第 61 秒双向回声成功，第 120 秒候选到期即清除，设备仍可用。重复登记保留通道，撤销后旧通道不能补投。同秒连续发送 33 帧，转发 32 帧，发送端以 LIMITED 关闭。桌面异常时手机收到 DESKTOP_OFFLINE。未验证云上真实休眠和计费 |
| 旧局域网路径 | D:\harness\src-tauri\src\mobile_access\mod.rs 去掉新增首行 `mod relay;` 后其余 467 行与基线逐行一致，第 19、219 行仍为 38473 和原地址监听。两次提交中 D:\harness\src-tauri\src\mobile_access\server.rs、D:\harness\src-tauri\src\mobile_access\server_tests.rs、D:\harness\src-tauri\src\mobile_access\storage.rs、D:\harness\src-tauri\src\mobile_protocol.rs、D:\harness\src-tauri\src\runner\mobile.rs、D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\DesktopLink.kt、D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\ConnectionPlugin.kt 及 D:\harness\src\mobile 的 Git 对象 ID 分别相同。原 HTTPS 错证、错域、配对、换票、条件读取、解绑、Windows 身份恢复和内存认领回归通过 |

### 本地边界和审查依据

对照 D:\harness\t283-remote-connection-plan.md 第 3.1、4、6、7 节、D:\harness\t283-remote-connection-plan-review.md 第三、六节、D:\harness\t284-remote-step1-transport-split.md 和 D:\harness\t284-remote-step1-transport-split-review.md，逐项核对两个提交和复跑结果。

D:\harness\src-tauri\src\mobile_access\relay_tests.rs 第 130–230、272–300 行使用进程环境白名单，禁用远端元数据、指标和环境文件加载。Wrangler 以 dev --local 启动，服务和检查端口绑定 127.0.0.1。Rust 测试在回环终止 TLS，再将字节流转入正式 Worker。签名私钥及临时 TLS 身份仅在内存生成，JVM 从标准输入取得测试证书和临时票。D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\RelayLinkTest.kt 第 42–67 行注入回环地址和临时信任锚，复用正式 Probe.run。此闭环未覆盖 Android 实机 ProxySelector、VPN 或系统信任库。

新模块没有应用启动入口。未接真实业务、生产凭据、生产状态写入、真实模型或邮件回调。未注册账号、部署或试点公网，未发布、安装或改手机界面。未新建测试工程、隔离环境或测试数据库。

### 命令与结果

Node 22.23.3、Wrangler 4.176.0、JDK 21、Kotlin 2.3.21。本轮使用原仓库及已有依赖缓存。仓库内四组测试共 91 项通过。上面的代理问题来自补充复核，现有测试未覆盖该配置。

~~~powershell
$ErrorActionPreference = 'Stop'
$cache = "$env:USERPROFILE\.gradle\caches\modules-2\files-2.1"
$jars = @('kotlin-stdlib-2.3.21.jar','okhttp-4.12.0.jar','okio-jvm-3.6.0.jar','junit-4.13.2.jar','hamcrest-core-1.3.jar','kotlin-compiler-embeddable-2.3.21.jar','kotlin-script-runtime-2.3.21.jar','kotlin-reflect-2.3.21.jar','kotlin-daemon-embeddable-2.3.21.jar','kotlinx-coroutines-core-jvm-1.9.0.jar','annotations-13.0.jar')
$files = Get-ChildItem -LiteralPath $cache -File -Filter '*.jar' -Recurse | Where-Object { $_.Name -in $jars }
if (@($files).Count -ne $jars.Count) { $files.Name; throw 'Jar count' }
$cp = $files.FullName -join ';'
$out = 'D:\harness\src-tauri\target\relay-jvm'
$env:RELAY_TEST_CP = "$out;$cp"
$env:WRANGLER_CLI = (Get-Item -LiteralPath "$env:LOCALAPPDATA\npm-cache\_npx\51a813340f790e87\node_modules\wrangler\wrangler-dist\cli.js").FullName
$src = 'D:\harness\src-tauri\gen\android\app\src'
$sources = foreach ($c in 'ConnectionAuth','TaskRoute','RelayLink') {
    "$src\main\java\com\harness\mobile\$c.kt"
    "$src\test\java\com\harness\mobile\$($c)Test.kt"
}
java -cp $cp org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect -jvm-target 1.8 -classpath $cp -d $out $sources
if ($LASTEXITCODE) {exit $LASTEXITCODE}
java -cp $env:RELAY_TEST_CP org.junit.runner.JUnitCore com.harness.mobile.ConnectionAuthTest com.harness.mobile.TaskRouteTest com.harness.mobile.RelayLinkTest
cargo test --manifest-path 'D:\harness\src-tauri\Cargo.toml' --locked --offline --no-default-features --lib mobile
cargo test --manifest-path 'D:\harness\src-tauri\Cargo.toml' --locked --offline --no-default-features --lib mobile_access::relay::tests::local_wss -- --ignored --nocapture
node --experimental-strip-types 'D:\harness\relay\worker.test.mjs'
$ErrorActionPreference = 'Stop'
$types = "$env:LOCALAPPDATA\npm-cache\_npx\51a813340f790e87\node_modules\@cloudflare\workers-types\index.d.ts"
node "$env:LOCALAPPDATA\npm-cache\_npx\a322a253dbd59f36\node_modules\typescript\bin\tsc" --noEmit --strict --skipLibCheck --target ES2022 --lib ES2022 --module ESNext $types D:\harness\relay\worker.ts
if ($LASTEXITCODE) {exit $LASTEXITCODE}
rustfmt --edition 2021 --check --config skip_children=true D:\harness\src-tauri\src\mobile_access\mod.rs D:\harness\src-tauri\src\mobile_access\relay.rs D:\harness\src-tauri\src\mobile_access\relay_tests.rs
if ($LASTEXITCODE) {exit $LASTEXITCODE}
git -C D:\harness diff --check 0378606 6a08f1a
~~~

| 检查 | 结果 |
|---|---|
| Rust 手机模块 | 71 通过，0 失败，1 项显式运行，193 项过滤。保留 imap-proto 0.10.2 的既有未来兼容性警告 |
| local_wss | 1 通过，0 失败。初次受限环境无法启动 esbuild，报 spawn EPERM。获准后以相同命令重跑，无清表、改测试或放宽断言 |
| Kotlin/JVM | JUnit 15 通过，0 失败 |
| Node | 4 通过，0 失败。清理后复跑 4 通过 |
| TypeScript、rustfmt、Git 差异空白 | 全部通过，清理后复查通过 |
| 补充核对 | node --experimental-strip-types --input-type=module - 以标准输入运行上述逐事件场景。node --input-type=module - 使用只读 SQLite 连接查询 SELECT key,value FROM _cf_KV。两项断言通过。下方代理选择实测发现阻断项 |

### 代理问题复现命令

在上面的 Cargo 和 JVM 测试完成后、清理前执行。命令读取被审版本的行号，从标准输入编译测量代码，使用原工程生成的依赖。桩类型只提供方法所需的两个错误名。初次单独编译未带过程宏搜索目录，抽取方法时还缺外层模块，补齐编译上下文后得到前述结果。未改被审文件。

~~~powershell
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath 'D:\harness\src-tauri\target\debug\build'
$libs=Get-ChildItem -LiteralPath $PWD.Path -File -Recurse -Filter '*.rlib'
$paths=(Get-ChildItem -LiteralPath $PWD.Path -File -Recurse | Where-Object Extension -In '.dll','.rlib','.rmeta').DirectoryName | Sort-Object -Unique | ForEach-Object { '-L' + [IO.Path]::GetRelativePath($PWD.Path,$_) }
$hyper=($libs | Where-Object Name -like 'libhyper_util-*.rlib').FullName
$binary='D:\harness\src-tauri\target\relay-jvm\review_system.exe'
"hyper-util=$hyper"
$src=Get-Content -LiteralPath 'D:\harness\src-tauri\src\mobile_access\relay.rs' -Encoding utf8
$body=@(
'mod probe {'
'use hyper_util::client::proxy::matcher::Matcher;'
$src[30]
'#[derive(Debug)] enum Failure { Config, Proxy }'
$src[50]; $src[152..156]; $src[215..222]; $src[238..259]
'}'
@'
pub fn check() {
    std::env::remove_var("REQUEST_METHOD");
    std::env::set_var("ALL_PROXY","");
    std::env::set_var("NO_PROXY","excluded.invalid");
    let e=Endpoint{host:"relay.probe.invalid".to_owned(),proxy:Proxy::System};
    for v in ["127.0.0.1:8123","http=127.0.0.1:8122;https=127.0.0.1:8123","https=127.0.0.1:8123"] {
        std::env::set_var("HTTP_PROXY",v);
        std::env::set_var("HTTPS_PROXY",v);
        println!("{v} => {:?}",e.proxy());
    }
}
}
fn main(){probe::check()}
'@
) -join [Environment]::NewLine
$body | rustc --edition=2021 -A dead_code -C debuginfo=0 --extern "hyper_util=$hyper" @paths -o $binary -
if ($LASTEXITCODE) {exit $LASTEXITCODE}
& $binary
~~~

### 文件、清理与偏离

被审提交含四份方案文件。另改 D:\harness\src-tauri\src\mobile_access\mod.rs 接入编译，D:\harness\src-tauri\Cargo.toml 与 D:\harness\src-tauri\Cargo.lock 声明及锁定依赖，三份测试源码分别验证 Worker、Rust 闭环和 Kotlin/JVM，两份报告记录执行与复核。**本轮只更新 D:\harness\t285-remote-step2-relay-review.md**，保留原执行报告 D:\harness\t285-remote-step2-relay.md 和被审代码。D:\harness\AGENTS.md 的既有修改及 39 份未跟踪历史报告均逐文件核对 SHA-256，一致，未并入本次变更。

清理前核对绝对路径、Git 跟踪、链接、进程、文件独占读取和未归档产物。仅清理本轮生成项。复测如下。

| 目录 | 清理前字节 | 清理后字节 | 结果 |
|---|---:|---:|---|
| D:\harness\src-tauri\target | 6,364,509,227 | 3,259,259,926 | 清理 4,454 个文件，3,105,249,301 字节。跳过直接含硬链接的 19 个目录，剩 898 个文件，215 个硬链接。目录和文件路径集、体积与开工时一致 |
| D:\harness\relay\.wrangler | 2,058,100 | 0 | 重启及只读检查完毕后清理 39 个本轮生成文件，目录恢复为不存在 |
| D:\harness\target、D:\harness\node_modules、D:\harness\dist | 0 | 0 | 均不存在 |

原有残留在 D:\harness\src-tauri\target\debug、D:\harness\src-tauri\target\release、D:\harness\src-tauri\target\aarch64-linux-android\release、D:\harness\src-tauri\target\armv7-linux-androideabi\release、D:\harness\src-tauri\target\i686-linux-android\release、D:\harness\src-tauri\target\x86_64-linux-android\release。

**偏离**　被审实现的系统代理选择不符合方案第 52 行，失败耗时记录也不完整。本轮审查操作无偏离，未代替执行步骤修复代码。

本轮难度建议 high，执行目标 xhigh，审查目标 max。实际执行模型和实际生效档位均为执行端未提供。本轮 GPT 单独核对已提交实现，未取得跨模型独立批准。

## agent 自己加的

无。
