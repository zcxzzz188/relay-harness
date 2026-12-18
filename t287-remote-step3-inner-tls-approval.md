# T287 · 远程连接第 3 步执行报告

## 提示词要求的

**本地闭环通过，审查结论为通过。** 2026-12-18 续跑。依据 D:\harness\t283-remote-connection-plan.md 第 3.2、3.3、3.4 节及第 7 节第 3 步，对照 T284、T285、T286 执行及审查报告和 Git `e5fdaaba3212608f30e0cbf0a01a13d593193b52`。续跑先检查 Git 差异、已有代码与编译产物，接续原来的实现，补上远程写入同步和失败恢复回归。难度建议 xhigh，执行、审查目标均为 max。实际执行模型及实际生效档位均为“执行端未提供”。

### 执行结果

| 验收 | 实测和约束 |
|---|---|
| 固定身份 | 两端只允许 TLS 1.3、`harness-remote/2` 和完整握手。关闭早期数据、恢复和会话票。手机按扫码 DER SHA-256 固定单张自签叶，核对有效期、唯一 SAN `desktop.harness.invalid`、数字签名、服务器用途、自签及握手签名。桌面证书有效期一年，提前 30 天提示。换证后扫码、恢复激活、换票、解绑四种请求均在发秘密前终止。错误或缺失 ALPN、TLS 1.2、错用途、错误 SAN、过期和未生效证书均被拒绝。 |
| 收件后对码 | 远程二维码不超过 1,024 字节，登记 ACK 后展示，有效期 120 秒。桌面状态只保留一次票摘要。手机在 READY 和握手完成时均无码。仅收到有效的 PAIR_PENDING 后，双方按方案的七段长度前缀上下文和 `EXPORTER-Harness-Pair-v2` 计算同一六位码。篡改、跨握手重放、旧码、错码、错误请求号、拒绝、断线、超时及复用通道号均被拦截。 |
| 真实计时 | 在同一条回环桌面连接上，第 61 秒仍在线，待批项不变，重复接入返回 409。第 121 秒桌面仍在线，未批项及旧槽消失，旧请求不能批准，旧票重入返回 401，手机通道关闭。按时批准、登记重试跨越对码截止的用例仍可激活。 |
| 登记 ACK | 先持久化候选，登记确认后才发 GRANT。验证 ACTIVATE 后一次写入正式设备，登记确认后才发 ACTIVE。分别丢弃登记确认，重发相同快照，重复确认无二次回复。正式登记未确认时，新通道也不能换票。连续丢确认到超时，重连后沿用同一生效记录。 |
| GRANT 与存储 | 丢 GRANT 或手机候选保存失败均未触发激活，候选过期或取消时旧设备保留。桌面候选或激活保存失败不会提前发凭据或替换设备。手机收到 ACTIVE 但正式记录保存未成功时，不发换票请求，仍可用原候选核实。 |
| ACTIVATE 与 ACTIVE | 两个消息分别丢弃后重建桌面，从原手机记录核实。设备号、授权号、凭据摘要、路由标识不变，已激活者超过候选期仍可核实。重复提交时注入必失败的持久化回调仍收到同一 ACTIVE，验证没有第二次提交或换钥。 |
| 权限及撤销 | 候选不能换票、读状态、读任务、派发、改账号或解绑。设备 90 天，短令牌 15 分钟且限本次内层会话。默认仅 view，激活后只开放换票、身份 meta 与解绑，业务特性为空。撤销、本人解绑、移除 tasks 或 accounts 均清旧会话并撤下旧槽。降权保留缩减后的权限记录，须重扫。停用清设备授权并推进服务代次。外层拒绝不删除手机记录。 |

**旧局域网保留。** 旧 HTTPS 服务与测试、任务认领、Android 插件命令白名单、本地网络权限清单及原鉴权代码与基线相同。旧监听端口 38473、旧二维码与配对流程、原存储名和别名保留。桌面新增显式兼容模式和互斥检查。收件后才亮码针对远程 v2，旧 v1 仍沿用原对码时序。不自动回退，不接入第 4 步任务和账号业务。

### 文件与范围

下表列出全部 21 个实现、依赖和测试文件。方案列出的 7 个位置之外，补充文件用于模块接入、两端状态机、路由登记、手机阶段提示和本地验收。

| 绝对路径 | 用途 |
|---|---|
| `D:\harness\relay\worker.test.mjs` | 以合成截止时间和连接验证登记重传、激活跨截止及撤销顺序。 |
| `D:\harness\relay\worker.ts` | 在原 Room 增加版本化的整组路由登记、ACK、限时激活槽和关闭通知。仅在登记后转发内层密文，保留原探测。 |
| `D:\harness\src-tauri\Cargo.lock` | 锁定新增直接依赖，供离线和四架构构建复现。 |
| `D:\harness\src-tauri\Cargo.toml` | 共享 rustls、JNI、证书验证、编码及随机数依赖。桌面使用常量时间比较。 |
| `D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\ConnectionPlugin.kt` | 远程码确认域名和实例，分开处理候选、正式身份、状态和后台取消。旧码沿用原逻辑。 |
| `D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\DesktopLink.kt` | 两类记录分开使用 Keystore 和 AtomicFile。远程记录显式同步并回读，旧局域网文件名、别名和保存流程保留。 |
| `D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RelayLink.kt` | 复用已校验的 WSS 和代理选择。把代理等待算入收件前 8 秒。 |
| `D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RemotePair.kt` | 串行处理 OkHttp 密文、私有 JNI 事件及两次保存回调，避免跨连接复用状态。 |
| `D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\RelayLinkTest.kt` | 用 JVM 运行真实 JNI 和回环 WSS，模拟手机候选保存失败，测试代理选择超时。 |
| `D:\harness\src-tauri\src\lib.rs` | 声明共用的内层 TLS 模块。 |
| `D:\harness\src-tauri\src\mobile_access\mod.rs` | 沿用任务写锁，增加远程配置、恢复、命令、收件事件及入口互斥，共用二维码像素生成。 |
| `D:\harness\src-tauri\src\mobile_access\relay.rs` | 复用出站连接和签票，支持恢复签名密钥，放行受限的 TLS 数据片段。 |
| `D:\harness\src-tauri\src\mobile_access\relay_tests.rs` | 在现有回环入口加入 61 秒、121 秒实测及 Kotlin、JNI、Room 批准闭环。 |
| `D:\harness\src-tauri\src\mobile_access\storage.rs` | 单独保存远程实例、证书、路由密钥、候选和生效记录，沿用用户级 DPAPI 和跨进程锁。 |
| `D:\harness\src-tauri\src\mobile_access\remote.rs` | 桌面处理一次票、对码、授权、登记重试、激活、只读身份核验及撤销。 |
| `D:\harness\src-tauri\src\mobile_access\remote_tests.rs` | 在内存中对握手、丢包、超时、持久化失败及撤权做断言。 |
| `D:\harness\src-tauri\src\mobile_protocol.rs` | 开放双端已有帧编解码，限定新登记和确认帧结构。 |
| `D:\harness\src-tauri\src\remote_tls.rs` | 固定 TLS 配置、叶证书及签名验证、内层帧和会话确认码。 |
| `D:\harness\src-tauri\src\remote_tls\phone.rs` | 手机原生状态机与私有 JNI，限制可发送的操作和可返回的结果。 |
| `D:\harness\src\MobileAccessSettings.tsx` | 远程配置、显示二维码、批准提示、权限和撤销。原 IP 入口保留在兼容模式。 |
| `D:\harness\src\mobile\main.tsx` | 显示扫码和待核实阶段，清除过期与后台确认码，丢弃迟到的状态结果。 |

两份报告为 D:\harness\t287-remote-step3-inner-tls-approval.md 和 D:\harness\t287-remote-step3-inner-tls-approval-review.md。

### 验证结果与复现命令

| 验证 | 最终结果 |
|---|---|
| Rust mobile | 87 通过、0 失败、2 项闭环另跑、193 过滤。含 14 项远程测试，覆盖原 HTTPS 错证、域名、换票、条件读取、解绑、持久身份恢复、权限竞争和队列认领回归。 |
| Rust 两项本地闭环 | 2 通过、0 失败，最终 133.12 秒。测试程序 SHA-256 前 16 位 `0F0B1104738AC26B`，调试 JNI 库 `5E358D4A79196B8A`。实际经过 OkHttp、回环 WSS、Wrangler 本地 Room、JNI 与 Rust 内层 TLS。核对六位码、批准、保存、激活、换票、只读 meta 和候选保存失败。重启后离线 503、重新登记和探测通过。 |
| Kotlin/JVM 和 Android 插件 | 原鉴权、路由及中继 17 项通过。Android SDK 37.0 和 Tauri debug 类库直编 6 个 Kotlin 文件通过。`javap` 确认 v2 写入先同步、提交后回读，异常走 failWrite。未用真机验证相机、Keystore 或文件系统。 |
| Worker 与静态检查 | Node 6 项通过。前端与 Worker 的 TypeScript 检查、Git 空白检查通过。其余 9 个 Rust 文件通过 rustfmt 默认模块排序检查。D:\harness\src-tauri\src\lib.rs 与基线都有 3 组模块顺序差异，保留无关模块顺序，关闭模块重排复核通过。 |

四次 Cargo 交叉编译均返回 0。NDK 29.0.14206865、API 24。`llvm-readelf` 和 `llvm-nm` 逐个核对 ELF 头及已定义的 `Java_com_harness_mobile_RemotePair_step`。以下均为调试库。

| ABI | 绝对路径 | ELF | SHA-256 前 16 位 |
|---|---|---|---|
| arm64-v8a | D:\harness\src-tauri\target\aarch64-linux-android\debug\libharness_lib.so | ELF64 AArch64 | D57A3291FB0BD339 |
| armeabi-v7a | D:\harness\src-tauri\target\armv7-linux-androideabi\debug\libharness_lib.so | ELF32 ARM | EC5BE322F4727F6B |
| x86 | D:\harness\src-tauri\target\i686-linux-android\debug\libharness_lib.so | ELF32 Intel 80386 | 0E958129879F091C |
| x86_64 | D:\harness\src-tauri\target\x86_64-linux-android\debug\libharness_lib.so | ELF64 x86-64 | FFF298CEA50E3F30 |

<details>
<summary>PowerShell 复现命令，使用原工程、本机依赖缓存和调试资源</summary>

本轮沿用已生成的 D:\harness\dist-mobile 进行四 ABI 编译。清理后重建前端依赖与资源时，可在 D:\harness 先运行 `npm ci --offline` 和 `npm run build:mobile`。下列命令按用途整理，JVM 测试和闭环共用类路径。JDK 21.0.11、Kotlin 2.3.21、Node 22.23.3。

~~~powershell
Set-Location -LiteralPath D:\harness
$ErrorActionPreference='Stop'
$env:CARGO_PROFILE_DEV_DEBUG='0'
$env:CARGO_PROFILE_TEST_DEBUG='0'
$manifest='D:\harness\src-tauri\Cargo.toml'
$env:ANDROID_HOME="$env:LOCALAPPDATA\Android\Sdk"
$env:NDK_HOME="$env:ANDROID_HOME\ndk\29.0.14206865"
$bin="$env:NDK_HOME\toolchains\llvm\prebuilt\windows-x86_64\bin"
$env:Path="$bin;$env:Path"
foreach($arch in 'aarch64-linux-android','armv7-linux-androideabi','i686-linux-android','x86_64-linux-android'){
    $key=$arch.Replace('-','_')
    $clang=$arch.Replace('armv7-', 'armv7a-')
    $cc="$bin\${clang}24-clang.cmd"
    Set-Item -Path "Env:CC_$key" -Value $cc
    Set-Item -Path "Env:CARGO_TARGET_$($key.ToUpper())_LINKER" -Value $cc
    cargo build --manifest-path $manifest --locked --offline --lib --no-default-features --target $arch
    if ($LASTEXITCODE) {exit $LASTEXITCODE}
    $so="D:\harness\src-tauri\target\$arch\debug\libharness_lib.so"
    Get-FileHash -LiteralPath $so | Format-List Path,Hash
    & "$bin\llvm-readelf.exe" -h $so | Select-String 'Class:|Machine:'
    $entry=& "$bin\llvm-nm.exe" -D --defined-only $so | Select-String ' T Java_com_harness_mobile_RemotePair_step$'
    if(!$entry){throw 'missing JNI'}
    $entry
}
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
javap -classpath D:\harness\src-tauri\target\relay-jvm\android -c -p com.harness.mobile.Vault
cargo test --manifest-path $manifest --locked --offline --no-default-features --lib mobile; if($LASTEXITCODE){exit $LASTEXITCODE}
cargo build --manifest-path $manifest --locked --offline --no-default-features --lib; if($LASTEXITCODE){exit $LASTEXITCODE}
cargo test --manifest-path $manifest --locked --offline --no-default-features --lib mobile_access::relay::tests::local_ -- --ignored --nocapture --test-threads=1
if ($LASTEXITCODE) {exit $LASTEXITCODE}
node D:\harness\node_modules\typescript\bin\tsc --noEmit -p D:\harness\tsconfig.json
if ($LASTEXITCODE) {exit $LASTEXITCODE}
$ErrorActionPreference='Stop'
node --experimental-strip-types 'D:\harness\relay\worker.test.mjs'
if ($LASTEXITCODE) {exit $LASTEXITCODE}
$types = "$env:LOCALAPPDATA\npm-cache\_npx\51a813340f790e87\node_modules\@cloudflare\workers-types\index.d.ts"
node "$env:LOCALAPPDATA\npm-cache\_npx\a322a253dbd59f36\node_modules\typescript\bin\tsc" --noEmit --strict --skipLibCheck --target ES2022 --lib ES2022 --module ESNext $types D:\harness\relay\worker.ts
if($LASTEXITCODE){exit $LASTEXITCODE}
$src = 'D:\harness\src-tauri\src'
$rustFiles = 'lib.rs','remote_tls.rs','remote_tls\phone.rs','mobile_protocol.rs','mobile_access\mod.rs','mobile_access\storage.rs','mobile_access\relay.rs','mobile_access\relay_tests.rs','mobile_access\remote.rs','mobile_access\remote_tests.rs' | ForEach-Object {Join-Path $src $_}
rustfmt --edition 2021 --config skip_children=true --check $rustFiles[1..9]
if($LASTEXITCODE){exit $LASTEXITCODE}
rustfmt --edition 2021 --config skip_children=true,reorder_modules=false --check $rustFiles[0]
if($LASTEXITCODE){exit $LASTEXITCODE}
git -c core.safecrlf=false diff --check
if($LASTEXITCODE){exit $LASTEXITCODE}
~~~

</details>

**异常与处理。** `D:\harness\src-tauri\gen\android\gradlew.bat -p D:\harness\src-tauri\gen\android --offline --no-daemon :app:compileUniversalDebugKotlin` 在 buildSrc 解析时无法离线找到 commons-io 2.16.1、asm-analysis 9.9 和 kotlin-gradle-plugin-idea 2.2.10。保留原工程和版本，使用现成 SDK、缓存类库与 K2 直接编译插件。未完成 Gradle 全工程构建，未打包。补充测试首编因 ServiceEpoch 未实现 Debug 而报 E0277，改为精确断言代次增加 1 后通过。保留原有的 imap-proto 兼容性、尚未接入的通道接口未使用及 Node SQLite 实验性提示。没有清表或削弱断言。

**本地边界。** 使用内存临时身份、合成数据和回环网络。Wrangler 仅在本机运行，不提供云凭据，子进程环境使用白名单。测试用内存保存和失败回调，停用生产审计，不执行真实模型、邮件或生产状态写入。结束后通过 Node SQLite 只读检查 D:\harness\relay\.wrangler\state\v3\do\harness-relay-Room 的 9 个本地实例，均只有 generation 这一项 KV。未建隔离环境、测试工程或独立测试数据库。未注册、部署、试点公网、发布、安装或操作真机。

### 清理及复测

清理前核对绝对路径、Git 跟踪、重解析点、硬链接、进程与独占读取、签名及未归档交付物。没有占用、受跟踪文件或待归档发布附件。运行中的已安装程序不在构建目录内，未结束进程。按规则跳过直接含硬链接的目录。下列体积按文件长度求和，包含硬链接的各个目录项。

| 路径 | 清理前字节 | 清理后字节 | 说明 |
|---|---:|---:|---|
| D:\harness\src-tauri\target | 22,236,702,703 | 7,425,964,392 | 清理 24,401 个可再生文件。保留 35 个直接含硬链接的目录，共 2,021 个文件，含 1,089 个硬链接 |
| D:\harness\target | 0 | 0 | 不存在 |
| D:\harness\node_modules | 84,006,032 | 0 | 清理 3,884 个文件 |
| D:\harness\dist | 0 | 0 | 不存在 |
| D:\harness\dist-mobile | 184,838 | 0 | 本次移动前端的 3 个生成文件 |
| D:\harness\relay\.wrangler | 5,866,006 | 0 | 全部验证和只读核验完成后清理本次 123 个中继测试生成文件 |

<details>
<summary>清理后复测仍含文件的 35 个目录</summary>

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
D:\harness\src-tauri\target\debug\incremental\harness_lib-26uwfi9ont2fa\s-hp705oekqr-09tc5gy-e8ilu1bxk4q8evpu3umwv6eg7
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

清理后复核测试程序 SHA-256 一致，再运行 `D:\harness\src-tauri\target\debug\build\harness\0451217b166baae4\out\harness_lib-0451217b166baae4.exe mobile --quiet`，87 通过。上面的 Worker 6 项、Worker TypeScript、Rust 格式和 Git 空白检查复测通过。两项依赖 JVM 类文件的WSS 回环在清理前已另跑，均仅使用本机回环。核对 21 个源文件与清理前 SHA-256 全部一致。

### 审查和提交范围

**审查结论为通过。** 单独 GPT 会话独立读代码、复跑 87 项 Rust 测试及 17 项 JVM、6 项 Worker 测试，核对四架构产物、JNI 和 Vault 字节码。审查认定换证不发秘密、未收件不亮码、旧码和错码失效，丢包时至多激活一次，未激活无法读写，撤权后旧会话与路由失效。真实计时闭环由执行方运行，审查核对其断言和输出。审查报告所记 135.16 秒为补充测试前的通过轮次，本报告列最终轮次。同模型分会话复核，不构成跨模型独立批准。

仅提交上述 21 个文件和两份 T287 报告。可用 `git -C D:\harness log -1 --format=%H -- D:\harness\t287-remote-step3-inner-tls-approval.md` 查本报告所在提交。保留 D:\harness\AGENTS.md 既有修改和 39 份未跟踪历史报告，复核文件内容均未改变，不纳入提交。编译期间 D:\harness\src-tauri\gen\schemas\acl-manifests.json 随目标重新生成，最终与基线相同。

### 偏离与限制

Gradle 离线构建受上述依赖解析限制。四 ABI 与手机插件均有独立编译证据，无整包、真机或公网结论。其余功能范围无偏离。

## agent 自己加的

无额外功能。收尾时尝试清理两份未跟踪的 Tauri 生成文件，自动审批因超出指定清理目录且可能涉及既有修改而拒绝。已停止该操作，D:\harness\src-tauri\gen\schemas\android-schema.json 和 D:\harness\src-tauri\gen\schemas\mobile-schema.json 均原样保留，未提交。
