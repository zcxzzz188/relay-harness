# T286 远程连接第 2 步代理补修执行报告

## 提示词要求的

Windows 分协议配置已选中 HTTPS 对应的代理。强制代理地址无效时返回 Failure::Proxy，未向中继直连。四组测试共 94 项通过。

2026-12-18，基线 48656e8fac3cc1ebaec49662af5d68125d0e7e0f。依据 D:\harness\t285-remote-step2-relay.md、D:\harness\t285-remote-step2-relay-review.md 和 D:\harness\t283-remote-connection-plan.md 第 51–52、158 行。建议 high，执行目标 xhigh，审查目标 max。实际执行模型和实际生效档位均为执行端未提供。

### 修复和实测

- D:\harness\src-tauri\src\mobile_access\relay.rs 原先把 Windows 的整串 ProxyServer 当单地址交给 hyper-util 解析，解析失败与命中例外都会进入直连。现在按 HTTPS_PROXY、已启用的当前用户 ProxyServer、ALL_PROXY 顺序取值。D:\harness\src-tauri\Cargo.toml 和 D:\harness\src-tauri\Cargo.lock 只补上对已经锁定的 windows-registry 0.6.1 的直接依赖。
- 单地址直接解析。分协议时忽略键名大小写与两侧空白，只接受唯一的 https 项。https 指目标协议，向所选代理发送 HTTP CONNECT。未指定代理或命中 NO_PROXY 或 Windows ProxyOverride 例外时允许直连。已启用且未命中例外却读取不到地址、只有 http 项、HTTPS 项重复、地址或端口无效、带凭据或不支持的代理协议均按代理错误处理。已选中的配置报错时不会改走 ALL_PROXY 或直连。原显式代理和非 Windows 路径保留。
- D:\harness\src-tauri\src\mobile_access\relay_tests.rs 对原例单地址、分协议和仅 https= 三种写法均断言得到 127.0.0.1:8123。另在原测试程序子进程注入同格式配置，走 Proxy::System 和实际 TCP 拨号，端口由回环监听器动态分配。HTTP 代理和 ALL_PROXY 指向同一错误目标，另设 HTTPS 代理和直连目标。未更改 Windows 注册表。

| 回环输入 | 实际结果 |
|---|---|
| 单地址、http 与 https 分设、仅 https 三例 | peer_addr 均为预期代理，收到完整 CONNECT relay.probe.invalid:443 和对应 Host 头 |
| 分协议，HTTPS 地址端口为 bad | 返回 Proxy，三个监听器均未收到连接 |
| 分协议，代理延迟 25 毫秒返回 407 | 仅 HTTPS 代理收到 CONNECT，返回 ProxyAuth，耗时断言通过。原显式代理 407 及同包正文用例也通过 |
| 分协议，NO_PROXY 命中 | 仅直连测试端口收到连接。另测 Windows 分号例外、完整主机与通配子域边界 |

### 失败耗时

桌面 ProbeDesktop::connect 从入口开始用单调时钟计时。失败通过 ConnectFailure 返回错误阶段与累计耗时，成功仍返回 connected_in。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RelayLink.kt 把计时起点提前到系统代理选择之前，选择异常和后续探测共用这个起点。D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\RelayLinkTest.kt 模拟选择器延迟后抛错，核验 PROXY 和实际耗时，再恢复 JVM 选择器。结果表示到成功或失败时的累计耗时，毫秒取整后极快失败仍可能显示 0。未引入各子阶段的独立计时或日志。

### 复跑结果

| 验证 | 结果 |
|---|---|
| Rust 手机模块及旧局域网 | 73 通过，0 失败，193 过滤，另 1 项闭环单跑。包含旧 HTTPS 配对、错证拒绝、换票、条件读取、解绑、Windows 重启身份与内存路由。6 个拨号子场景计作 1 项 |
| 本地双端 WSS | 1 通过。证书、验票、槽位、回声、换代、撤销、重启、离线拒收及重新登记均符合预期。Kotlin 离线 503 耗时 491 毫秒，登记后回声耗时 334 毫秒，RTT 28 毫秒。只读核对单个 Room 的 KV 仅有 generation，值为 3 |
| Kotlin/JVM | 16 通过，含原鉴权与路由 13 项和 RelayLink 3 项 |
| Node Worker | 4 通过，覆盖验票、同房转发、状态重建、失效和无效帧 |
| TypeScript、rustfmt、Git 空白 | 通过 |

首次跑本地 WSS 时受限环境启动 esbuild 报 spawn EPERM。权限流程允许后原命令重跑通过，未清表、未修改断言。保留 imap-proto 0.10.2 未来兼容性提示和 Node SQLite 实验性接口提示。

### 复现命令

以下 PowerShell 命令使用原工程和已有缓存。先编译 JVM 测试类，闭环通过后再只读核对本次 Room。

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
if ($LASTEXITCODE) {exit $LASTEXITCODE}
cargo test --manifest-path D:\harness\src-tauri\Cargo.toml --locked --offline --no-default-features --lib mobile
if ($LASTEXITCODE) {exit $LASTEXITCODE}
cargo test --manifest-path D:\harness\src-tauri\Cargo.toml --locked --offline --no-default-features --lib mobile_access::relay::tests::local_wss -- --ignored --nocapture
if ($LASTEXITCODE) {exit $LASTEXITCODE}
@'
import { DatabaseSync } from "node:sqlite";
import { readdirSync } from "node:fs";
import { deserialize } from "node:v8";
import assert from "node:assert/strict";
const path = "D:/harness/relay/.wrangler/state/v3/do/harness-relay-Room/";
const files = readdirSync(path).filter(s => /^[0-9a-f]+\.sqlite$/.test(s));
assert.equal(files.length, 1);
const db = new DatabaseSync(path + files[0], {readOnly:true});
const rows = db.prepare("SELECT key,value FROM _cf_KV").all();
assert.deepEqual(rows.map(r => [r.key, deserialize(r.value)]), [["generation", 3]]);
db.close();
console.log("One Room, generation 3 only");
'@ | node --input-type=module -
if ($LASTEXITCODE) {exit $LASTEXITCODE}
node --experimental-strip-types 'D:\harness\relay\worker.test.mjs'
if ($LASTEXITCODE) {exit $LASTEXITCODE}
$types = "$env:LOCALAPPDATA\npm-cache\_npx\51a813340f790e87\node_modules\@cloudflare\workers-types\index.d.ts"
node "$env:LOCALAPPDATA\npm-cache\_npx\a322a253dbd59f36\node_modules\typescript\bin\tsc" --noEmit --strict --skipLibCheck --target ES2022 --lib ES2022 --module ESNext $types D:\harness\relay\worker.ts
if ($LASTEXITCODE) {exit $LASTEXITCODE}
rustfmt --edition 2021 --check --config skip_children=true D:\harness\src-tauri\src\mobile_access\mod.rs D:\harness\src-tauri\src\mobile_access\relay.rs D:\harness\src-tauri\src\mobile_access\relay_tests.rs
if ($LASTEXITCODE) {exit $LASTEXITCODE}
git -C D:\harness diff --cached --check
~~~

### 清理和复测

清理前核对绝对路径、Git 跟踪、重解析点、硬链接、进程、独占读和发布产物。跳过直接含硬链接的 19 个目录，仅移除本轮生成的文件和空目录。清理后逐项比对文件与目录路径、体积及链接类型，与开工时一致。Node 4 项、TypeScript、rustfmt 和空白检查复测通过。

| 目录 | 清理前字节 | 清理后字节 | 结果 |
|---|---:|---:|---|
| D:\harness\src-tauri\target | 6,396,695,428 | 3,259,259,926 | 清理 4,455 个文件，保留 898 个原有文件，其中 215 个硬链接 |
| D:\harness\relay\.wrangler | 2,058,104 | 0 | 闭环和只读核对完成后移除本轮 39 个工具生成文件 |
| D:\harness\target、D:\harness\node_modules、D:\harness\dist | 0 | 0 | 均不存在 |

残留目录为 D:\harness\src-tauri\target\debug、D:\harness\src-tauri\target\release、D:\harness\src-tauri\target\aarch64-linux-android\release、D:\harness\src-tauri\target\armv7-linux-androideabi\release、D:\harness\src-tauri\target\i686-linux-android\release、D:\harness\src-tauri\target\x86_64-linux-android\release。

### 审查结论

D:\harness\t286-remote-step2-proxy-repair-review.md 的结论为**通过**。单独 GPT 会话对照基线复现误直连，另设 4 个监听端验证 13 组配置。分协议只向 HTTPS 对应端口发送 CONNECT，7 组无效配置均返回代理错误且没有拨号，例外、407 和失败计时回归通过。未取得跨模型批准。

### 范围与偏离

仅限第 2 步本机验证。未接入第 3 步，未建立隔离环境或测试工程，未注册、部署、发布、安装。未在真实网络、手机实机或 VPN 上验证。

**工作树限制**　开工时 D:\harness\AGENTS.md 已修改，另有 39 份未跟踪历史报告。逐文件核对状态和 SHA-256 一致。清除或提交这些文件会越出任务范围，故保留。本次只提交上述 6 个文件和两份 T286 报告，不遗留本次改动。其余无偏离。

## agent 自己加的

无。
