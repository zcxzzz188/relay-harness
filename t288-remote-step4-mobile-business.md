# T288 · 远程连接第 4 步手机业务本地执行报告

## 提示词要求的

2026-12-18。基线为 Git 6d329841090d66e7808b27d9805691e71d855ea4。依据 D:\harness\t283-remote-connection-plan.md 第 4 节、第 7 节第 4 步，核对 T284 至 T287 的执行、审查报告及 Git 历史。难度建议 high，执行、审查目标均为 xhigh。实际执行模型及实际生效档位均为执行端未提供。

**本地验收通过。** 手机经原生插件、内层 TLS 1.3 和本地中继访问桌面原有业务。旧局域网入口保留。远程失败不尝试私网连接。局域网和远程仍须显式选择，不能同时启用。

续跑先检查工作树、暂存区和现有编译产物，沿用已有读写实现及 18 项远程业务测试。先独立复跑 7 项只读、回执和权限检查，通过后分别运行派发、暂停、继续、接手、账号、模型、用量和解绑测试。补强了最小授权、交叉权限拒绝断言，并新增一项直接核对业务状态码的测试。最终再按同一顺序验证。真实回环先批准仅查看设备，核对读取、304 和越权拒绝，再批准有写权限的设备。

### 业务与验收证据

| 能力 | 授权和断言 |
|---|---|
| 只读任务 | view 可读筛选列表、详情、步骤结果、文件清单。用同一组合成数据逐项对照原路由，校验 ETag、304、30 + 1 条列表分页、4,096 个汉字与尾页、敏感字段裁剪。 |
| 目录、账号、模型、回执 | 派发目录需 view + tasks。账号状态、用量和模型配置需 view + accounts。回执限定原设备及对应业务权限。新设备查旧键返回 404。只有另一种业务权限时不能读取。 |
| 派发 | view + tasks。65,536 字节被受理，65,537 字节返回 413。丢响应后重新认证，原键查到 accepted，同键重试仅入队一次，首次认领后为 done，二次认领拒绝。 |
| 暂停 | view + tasks。旧修订返回 412，重复提交保持拒绝。有效请求丢包、查回执及重试后仍为 paused，旧任务不能认领。 |
| 继续、接手 | view + tasks。两项分别从暂停状态测试，收到 accepted 后仅新作业能认领一次，原作业和重复认领均失败，最终回执为 done。 |
| Codex 账号操作 | view + accounts。逐项测试上移、下移、停用、确认停用末账号、启用。对照修订、顺序和状态。缺少末账号确认或使用旧修订时拒绝且重试不生效。 |
| 模型配置 | view + accounts。合成配置中改 GPT 模型选择与档位，检查保存结果及修订更新。旧修订被拒，重试后配置文件字节不变。 |
| 用量刷新 | view + accounts。Codex、Gemini 分别模拟，丢响应后凭原键确认完成，同键重试返回原回执，每个提供方只触发一次合成回调。不同键过快刷新返回 429，等待 15 秒。 |
| 解绑、降权、撤销、停用 | 未激活设备在身份层无法转入任何业务。解绑须有有效会话，返回 204，丢包重放无效。撤销或移除任一权限后原路由和通道均失效，已解密未处理的读写和未发出的旧回复受拦截，旧队列不能认领。单纯重拨保留已受理任务。 |

每类业务写入都检查授权成功、缺权拒绝、丢弃密文响应、重新认证、原键查询及重试。桌面按设备和请求键复用既有回执与认领逻辑。202 仅代表受理，同键不同正文返回 409。初始保存失败不入队、不改配置，配置已写但最终回执保存失败时返回 uncertain，重试不会再次修改。服务限频跨重连保留，超限返回 429 和 60 秒等待时间。

手机沿用原 TaskQuery、TaskPage 和主窗口限制。原生层检查业务版本、桌面实例、设备回执作用域、请求号和权限。只有读请求可在短令牌失效时换票重查一次。写入前仅持久化实例、设备作用域、请求键和目标引用。未得到确认时只查回执，404 继续核实。人工重试要求原键、原正文和原修订仍在内存。远程失联或退后台清除可见业务内容。局域网沿用原元数据、存储键、路由和 HTTPS 鉴权。

### 文件范围

| 绝对路径 | 职责 |
|---|---|
| `D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\ConnectionAuth.kt` | 映射远程状态码，按 UTF-8 检查请求体，跨页面遵守限流等待时间。 |
| `D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\ConnectionPlugin.kt` | 按明确保存的版本选路，复用前台连接，候选未激活时拦截业务，退后台关闭会话。 |
| `D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RemotePair.kt` | 在同一原生工作线程串行收发，拆分外层帧，处理业务超时、回执和关闭。 |
| `D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\ConnectionAuthTest.kt` | 覆盖字节上限、状态映射和 Retry-After 倒计时。 |
| `D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\RelayLinkTest.kt` | 增加真实 JNI 只读、无权拒绝、账号读取、分片派发、查回执及同键重试。 |
| `D:\harness\src-tauri\src\codex_accounts.rs` | 合成账号夹具增加唯一序号，向原有夹具写入仓库内置模型样例。 |
| `D:\harness\src-tauri\src\mobile_access\mod.rs` | 仅测试时持有合成模型路径及用量回调记录。 |
| `D:\harness\src-tauri\src\mobile_access\relay_tests.rs` | 本地 Room 闭环接入合成任务、账号、配置、队列计数及取消候选后的登记确认。 |
| `D:\harness\src-tauri\src\mobile_access\remote_business_tests.rs` | 新增远程业务、跨权限、状态码、回执、丢包、配置保存和队列认领测试。 |
| `D:\harness\src-tauri\src\mobile_access\remote_tests.rs` | 覆盖未激活设备全部读写操作和激活后的特性声明。 |
| `D:\harness\src-tauri\src\mobile_access\remote.rs` | 校验会话、调用业务、回包前复核，区分服务代次与重拨代次。按中继帧率分片发送。 |
| `D:\harness\src-tauri\src\mobile_access\server_tests.rs` | 原 HTTPS 回归使用合成模型配置路径。 |
| `D:\harness\src-tauri\src\mobile_access\server.rs` | 共用原 Axum 路由、授权、响应上限、限频和回执逻辑。远程认领复核设备授权。 |
| `D:\harness\src-tauri\src\mobile_access\settings.rs` | 测试用原有修订检查和保存函数，目标限定为合成配置。生产保存路径不变。 |
| `D:\harness\src-tauri\src\mobile_protocol.rs` | 从 TaskQuery 构造受限操作，保留原始正文。远程元数据增加设备回执命名空间。 |
| `D:\harness\src-tauri\src\remote_tls.rs` | 传递原始字节，支持分片拼接和受限业务长度，保留控制帧上限。 |
| `D:\harness\src-tauri\src\remote_tls\phone.rs` | 原生层管理请求号、短令牌、读请求换票与回包匹配。写操作不自动重发。 |
| `D:\harness\src-tauri\src\router.rs` | 向同一 crate 的测试开放现有 checked_save，保存逻辑不变。 |
| `D:\harness\src\mobile\AccountScreen.tsx` | 远程设置按实例和设备核对未决请求，原文仅留在内存。 |
| `D:\harness\src\mobile\Control.tsx` | 记录未决任务请求，区分已受理与结果未知，限制原键重试。 |
| `D:\harness\src\mobile\main.tsx` | 声明远程回执作用域可选字段，局域网继续省略。 |
| `D:\harness\src\mobile\TaskScreen.tsx` | 核对远程身份和授权，失联、退后台清空远程页面并禁写。 |

D:\harness\src-tauri\src\android_connection.rs 已有类型化 IPC 和来源限制。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\TaskRoute.kt 与 D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\DesktopLink.kt 保留原局域网实现。远程操作枚举由共享 Rust 协议构造。D:\harness\src-tauri\src\runner\mobile.rs 的保存、去重和认领逻辑复用原实现。这四个文件未改动。

### 本地测试

| 检查 | 结果 |
|---|---|
| Rust 手机测试 | 106 通过，0 失败，2 项回环单跑，193 项无关测试已过滤。含新增文件内 19 项远程业务测试、原 HTTPS 回环、Windows 身份恢复、代理选址、配对、授权、条件读取、解绑、旧代次和队列回归。前述 7 项和 8 组专项均在 106 项内。 |
| 本机中继与 JNI | 2 通过，0 失败。最终 134.55 秒。第 61、121 秒桌面在线，未批准旧码失效。只读设备读任务和 304 成功，账号、模型、目录及派发被拒。候选保存失败后原设备仍有效。有权设备读取脱敏账号，发送包含 24,000 字符要求的分片派发，查回执并原键重试，桌面仅一个作业和一条回执。中继重启后拒绝旧代次，无离线投递。 |
| Android 插件与 JVM | 使用本机缓存 K2 编译原工程 6 个插件文件通过。JUnit 19 通过，0 失败。值域、UTF-8 上限、限流等待、鉴权、原有路由与代理测试通过。 |
| 前端和中继 | TypeScript 无输出类型检查通过。Worker 6 项通过，0 失败。 |
| 编译和静态检查 | Windows 调试 JNI 库离线编译通过。11 个协议、传输及业务 Rust 文件通过 rustfmt。Git 空白检查通过。保留内存通道未使用和 imap-proto 未来版本兼容性警告。 |

测试程序 SHA-256 前 16 位为 1F079D504810BF9B，调试 JNI 库为 C2540E191C36DEFC。测试中桌面身份采用内存存储，任务保存和队列为合成回调，生产审计关闭。用量回调计数，旧路径用空账号夹具。未传正式凭据，未向模型、邮件或用量服务发起真实请求。合成认领成功后即止。真实 WSS 通过回环地址、内存测试证书、Wrangler 本地 Room 和 OkHttp，子进程只继承运行必需的环境变量。

首次在受限环境启动 Wrangler 时，esbuild 子进程报 spawn EPERM，两项在启动阶段失败。获准后用相同测试重跑，先后两轮均通过，耗时 138.40 秒和 134.55 秒。新增状态码断言的格式换行按 rustfmt 修正后复测通过。未清表、未降低断言。

<details>
<summary>实际验证命令（PowerShell，复用原项目本地缓存）</summary>

运行时 D:\harness\node_modules 已存在。下列测试程序绝对路径对应本机工具链。若重新编译后哈希目录不同，以 Cargo 输出的 Running unittests 路径为准。

~~~powershell
Set-Location -LiteralPath D:\harness
$env:CARGO_PROFILE_DEV_DEBUG='0'; $env:CARGO_PROFILE_TEST_DEBUG='0'; $manifest='D:\harness\src-tauri\Cargo.toml'; cargo test --manifest-path $manifest --locked --offline --no-default-features --lib -- remote_reads_ remote_token_expiry remote_downgrade unactivated_cannot remote_identity_limits remote_version_denial --test-threads=1
if($LASTEXITCODE){exit $LASTEXITCODE}
$test='D:\harness\src-tauri\target\debug\build\harness\0451217b166baae4\out\harness_lib-0451217b166baae4.exe';foreach ($name in 'remote_dispatch_loss','remote_pause_loss','remote_resume_loss','remote_takeover_loss','remote_account_move','remote_model_save','remote_usage_loss','remote_expired_writes'){ & $test $name --test-threads=1; if ($LASTEXITCODE) { exit $LASTEXITCODE } }
cargo test --manifest-path $manifest --locked --offline --no-default-features --lib mobile -- --quiet
if ($LASTEXITCODE) {exit $LASTEXITCODE}
cargo build --manifest-path $manifest --locked --offline --no-default-features --lib
if ($LASTEXITCODE) {exit $LASTEXITCODE}
$ErrorActionPreference = 'Stop'
$cache = "$env:USERPROFILE\.gradle\caches\modules-2\files-2.1"
$jars = @('kotlin-stdlib-2.3.21.jar','okhttp-4.12.0.jar','okio-jvm-3.6.0.jar','junit-4.13.2.jar','hamcrest-core-1.3.jar','kotlin-compiler-embeddable-2.3.21.jar','kotlin-script-runtime-2.3.21.jar','kotlin-reflect-2.3.21.jar','kotlin-daemon-embeddable-2.3.21.jar','kotlinx-coroutines-core-jvm-1.9.0.jar','annotations-13.0.jar','annotation-jvm-1.9.1.jar')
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
$sources += "$src\main\java\com\harness\mobile\RemotePair.kt"
java -cp $cp org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect -jvm-target 1.8 -classpath $cp -d $out $sources
if ($LASTEXITCODE) {exit $LASTEXITCODE}
java -cp $env:RELAY_TEST_CP org.junit.runner.JUnitCore com.harness.mobile.ConnectionAuthTest com.harness.mobile.TaskRouteTest com.harness.mobile.RelayLinkTest
if ($LASTEXITCODE) {exit $LASTEXITCODE}
$sdk = "$env:LOCALAPPDATA\Android\Sdk\platforms\android-37.0\android.jar"
$tauri = "$env:USERPROFILE\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\tauri-2.12.7\mobile\android\build\intermediates\compile_library_classes_jar\debug\bundleLibCompileToJarDebug\classes.jar"
$libs = Get-ChildItem "$env:USERPROFILE\.gradle\caches\9.6.1\transforms" -Recurse -File -Filter classes.jar | Where-Object {$_.Directory.Parent.Name -in @('activity-1.10.1','appcompat-1.7.1','core-1.13.1','fragment-1.5.4','lifecycle-runtime','lifecycle-viewmodel','lifecycle-viewmodel-savedstate','savedstate','zxing-android-embedded-4.3.0','drawerlayout-1.1.1','customview-1.1.0')}
$deps=Get-ChildItem $cache -Recurse -File -Filter *.jar | Where-Object Name -in 'core-3.4.1.jar','lifecycle-common-jvm-2.10.0.jar','collection-1.1.0.jar'
$androidCp = (@($cp,$sdk,$tauri)+$libs.FullName+$deps.FullName) -join ';'
$files = foreach ($name in 'ConnectionPlugin','DesktopLink','ConnectionAuth','TaskRoute','RelayLink','RemotePair') { "$src\main\java\com\harness\mobile\$name.kt" }
java -cp $cp org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect -jvm-target 1.8 -classpath $androidCp -d D:\harness\src-tauri\target\relay-jvm\android $files
if ($LASTEXITCODE) {exit $LASTEXITCODE}
& $test mobile_access::relay::tests::local_ --ignored --nocapture --test-threads=1
if ($LASTEXITCODE) {exit $LASTEXITCODE}
node D:\harness\node_modules\typescript\bin\tsc --noEmit -p D:\harness\tsconfig.json
if ($LASTEXITCODE) {exit $LASTEXITCODE}
node --experimental-strip-types 'D:\harness\relay\worker.test.mjs'
if ($LASTEXITCODE) {exit $LASTEXITCODE}
$rustDir='D:\harness\src-tauri\src'
$rustFiles='mobile_access\mod.rs','mobile_access\remote.rs','mobile_access\relay_tests.rs','mobile_access\remote_tests.rs','mobile_access\remote_business_tests.rs','mobile_access\server.rs','mobile_access\server_tests.rs','mobile_access\settings.rs','mobile_protocol.rs','remote_tls.rs','remote_tls\phone.rs' | ForEach-Object {Join-Path $rustDir $_}
rustfmt --edition 2021 --config skip_children=true --check $rustFiles
if ($LASTEXITCODE) {exit $LASTEXITCODE}
git -c core.safecrlf=false diff --check
~~~

</details>

### 构建目录清理与复测

清理前核对四个绝对路径、Git 跟踪、进程路径、文件独占读取、链接、未归档安装包和签名附件。四处均无 Git 跟踪文件、占用或待归档附件。按直接含硬链接的目录跳过，其他可再生文件共清理 8,848 个。字节数按各文件目录项长度相加，含硬链接，不能直接换算成物理释放空间。

| 绝对路径 | 清理前字节 | 清理后字节 | 结果 |
|---|---:|---:|---|
| D:\harness\src-tauri\target | 9,442,983,769 | 7,506,922,845 | 清理 4,964 个文件。保留 35 个含硬链接的目录，内有 2,278 个文件，其中硬链接 943 个。 |
| D:\harness\target | 0 | 0 | 不存在 |
| D:\harness\node_modules | 84,006,032 | 0 | 清理 3,884 个文件 |
| D:\harness\dist | 0 | 0 | 不存在 |

清理后测试程序与 JNI 库 SHA-256 均未变。再次运行 D:\harness\src-tauri\target\debug\build\harness\0451217b166baae4\out\harness_lib-0451217b166baae4.exe mobile --quiet，106 通过。Worker 6 项、Rust 格式和 Git 空白检查复测通过。JVM、闭环和前端类型检查在清理前完成。复核 22 个源文件内容与审查时一致。

<details>
<summary>清理后全部仍含文件的目录</summary>

~~~text
D:\harness\src-tauri\target\aarch64-linux-android\debug
D:\harness\src-tauri\target\aarch64-linux-android\debug\build\harness\82f51fef16c816db\out
D:\harness\src-tauri\target\aarch64-linux-android\release
D:\harness\src-tauri\target\aarch64-linux-android\release\build\harness\e26653d550235edf\out
D:\harness\src-tauri\target\armv7-linux-androideabi\debug
D:\harness\src-tauri\target\armv7-linux-androideabi\debug\build\harness\649d6e5a43154e65\out
D:\harness\src-tauri\target\armv7-linux-androideabi\release
D:\harness\src-tauri\target\armv7-linux-androideabi\release\build\harness\e2d7f8adf041b1d4\out
D:\harness\src-tauri\target\debug
D:\harness\src-tauri\target\debug\build\harness\0451217b166baae4\out
D:\harness\src-tauri\target\debug\build\harness\240ab21d82dbaedd\out
D:\harness\src-tauri\target\debug\build\harness\26b1399244f314b0\out
D:\harness\src-tauri\target\debug\build\harness\6de30fc26d15cfd4\out
D:\harness\src-tauri\target\debug\build\harness\fce81c1403bcce31\out
D:\harness\src-tauri\target\debug\build\ring\22ae8dce85a1f0d4\out
D:\harness\src-tauri\target\debug\build\ring\8e2f8a09ab1452aa\out
D:\harness\src-tauri\target\debug\build\vswhom-sys\0e1f8514328986ed\out
D:\harness\src-tauri\target\debug\build\vswhom-sys\967056ac9b20b931\out
D:\harness\src-tauri\target\debug\build\vswhom-sys\bec91cd747a5446b\out
D:\harness\src-tauri\target\debug\incremental\harness_lib-10bs2tqgnfb1u\s-hp3ndx230c-1rb3r9x-8gg93809dgen0a8viou2092pt
D:\harness\src-tauri\target\debug\incremental\harness_lib-26uwfi9ont2fa\s-hp72fanl83-19cf5nb-af47jcyagj0pnm3yc50p3y3yp
D:\harness\src-tauri\target\debug\incremental\harness_lib-3n948fumxfbtm\s-hp6xrlrjdx-1v1u6o2-0u4zjyks5a5txp6hqinkrd5p7
D:\harness\src-tauri\target\i686-linux-android\debug
D:\harness\src-tauri\target\i686-linux-android\debug\build\harness\d78ed986f7af3612\out
D:\harness\src-tauri\target\i686-linux-android\release
D:\harness\src-tauri\target\i686-linux-android\release\build\harness\e77e04529b08f237\out
D:\harness\src-tauri\target\release
D:\harness\src-tauri\target\release\build\harness\570f52266d5b4c3a\out
D:\harness\src-tauri\target\release\build\harness\a3f1e76b8e0212b2\out
D:\harness\src-tauri\target\release\build\ring\b8f814a878df31cc\out
D:\harness\src-tauri\target\release\build\vswhom-sys\a93843263996e320\out
D:\harness\src-tauri\target\x86_64-linux-android\debug
D:\harness\src-tauri\target\x86_64-linux-android\debug\build\harness\0d62e3389423234d\out
D:\harness\src-tauri\target\x86_64-linux-android\release
D:\harness\src-tauri\target\x86_64-linux-android\release\build\harness\e30647783d0a6da4\out
~~~

</details>

### 审查及提交

**审查结论为通过，限第 4 步本地实现。** 独立 GPT 审查会话先核对只读、权限和回执，再逐项验证写操作。其复跑 Rust 106 项、JVM 19 项均通过，核对了两项回环的测试代码、程序哈希及执行方结果。审查确认任务和配置都能按原键找回回执，丢响应后不重复执行。降权、撤销、停用能阻止旧请求和旧认领。旧局域网回归通过。同类 GPT 分会话复核，未取得跨模型独立批准。

只提交以上 22 个源码及测试文件、D:\harness\t288-remote-step4-mobile-business.md 和 D:\harness\t288-remote-step4-mobile-business-review.md。可用下列命令查询本报告与实现所在提交。

~~~powershell
git -C D:\harness log -1 --format=%H -- D:\harness\t288-remote-step4-mobile-business.md
~~~

续跑时已有 D:\harness\AGENTS.md 的修改、39 份未跟踪历史报告、D:\harness\src-tauri\gen\schemas\android-schema.json 和 D:\harness\src-tauri\gen\schemas\mobile-schema.json。对照续跑时 SHA-256 均未变，全部排除。D:\harness\relay\.wrangler 是续跑时已有的本地中继状态，回环测试使用原工作区并产生本地运行记录，未清表、未提交。

### 偏离及证据边界

功能范围无偏离。中断前读写代码已同时存在，Git 历史没有记录首次逐项启用的时点。能核实的是续跑后的先读后写验证顺序、每项权限与副作用，以及真实本地中继先只读再授权的结果。仅做本地实现与测试。没有另建环境、测试工程或测试数据库，没有注册账号、部署公网、试点、发版、安装或使用真机。未做第 5 步网络切换和时延验收。Android 证据为原插件直编及本机 JVM/JNI 回环，未构建整包。

## agent 自己加的

无。
