# T288 · 手机远程业务第 4 步提交后复审

## 提示词要求的

~~~json
{"verdict":"通过","reason":"本轮独立复跑 135 项全部通过。远程只读结果与原业务路由一致，未激活、撤销、降权及缺权请求均被拦截。受理后丢包可按原键查询，任务和配置重试未重复生效。真实本机中继上分片派发重试后仅一个作业、一条回执。旧 HTTPS 回归通过，未发现自动回退。结论限第 4 步本地实现。"}
~~~

2026-12-18。审查对象为 Git 41851e5e985ffe5d2bd150c1c667661e6516d0cf，父提交为 6d329841090d66e7808b27d9805691e71d855ea4。原提交含 22 个源码和测试文件、执行报告、提交前审查报告。本轮只更新 D:\harness\t288-remote-step4-mobile-business-review.md。已逐项对照 Git 与 D:\harness\t288-remote-step4-mobile-business.md 第 29–57 行，22 个文件均在清单中，未发现被审代码与工作树有差异。提交前的审查记录保留在被审提交中。

按 D:\harness\t283-remote-connection-plan.md 第 81、87–100、114–116、160–164 行及方案审查、T284 至 T287 执行和审查记录核对。T285 的分协议代理问题按 T286 补修后的实现验收。本次由单独的 GPT 审查会话阅读差异、检查原业务调用和运行测试，未取得跨模型独立批准。建议 high，按本任务封顶，执行和审查目标均为 xhigh。实际执行模型和生效档位均为执行端未提供。

### 先只读，再检查写入

先以合成回执运行 7 项只读、权限和身份检查。全部通过后依次单跑 8 组写入，再跑 5 项交叉检查。这 20 项已计入 106 项 Rust 常规回归。实际本机中继也先批准只读设备，核对能读、不能写，最后批准有写权限的设备。父提交与被审提交之间只有一次整体提交，可核实本轮验证顺序、各项开启条件和运行结果，无法从 Git 证明首次编码时各写操作的启用时点。

| 只读能力 | 本轮核对结果 |
|---|---|
| 任务列表、详情、结果和文件清单 | 同一份合成状态，分别经本地原路由和远程内层 TLS 查询。三类响应数据及 ETag 相同，条件读取均返回 304。只授 view 时筛选 31 条任务，分为 30 和 1 条。中文结果先读 4,096 字，再读尾页和文件名，未带出私有标记。 |
| 派发目录、账号、用量、模型与回执 | 目录和任务回执需 view + tasks，账号、模型和配置回执需 view + accounts。仅 view、交叉权限或缺 view 均不能得到相应数据。用预置的两类回执对照原路由，另一设备查询原键为 404，缺业务权限查询已有回执为 403。 |
| 未激活、降权、撤销、停用 | 未激活候选逐项尝试 17 类请求，均未得到访问令牌或进入业务路由。分别移除 tasks、移除 accounts、撤销后，旧通道和旧路由被拒，已解密的未处理读写不能继续。待发送的元数据在撤销后不再可发。降权、撤销及停用均阻止已入队的旧作业认领。普通重拨保持原服务代次，原作业仍仅能认领一次。 |

逐路由对照见 D:\harness\src-tauri\src\mobile_access\remote_business_tests.rs 第 124–346、770–913 行，未激活及旧路由复核见 D:\harness\src-tauri\src\mobile_access\remote_tests.rs 第 287–383 行。D:\harness\src-tauri\src\mobile_access\remote.rs 第 53–126、619–783、1093–1157 行在进入业务、生成回复和发送分片处核对会话。降权保存后原路由被清空，原设备即使保留另一种权限也无法沿旧会话继续取数。

### 每项写入的权限、回执与副作用

下表行号均指 D:\harness\src-tauri\src\mobile_access\remote_business_tests.rs。第 385–430 行的共用检查覆盖前六行操作。先验证仅查看、只具另一种写权限、缺查看权限均拒绝，且没有登记该键。再授所需最小权限，丢弃响应，重新认证查原回执，重发同键同正文，最后只改正文空格确认冲突且原回执不变。用量和解绑另有断言。

| 操作 | 允许条件和实测结果 | 行号 |
|---|---|---|
| 派发 | view + tasks。65,536 字节受理，65,537 字节被拒。202 对应 accepted，同键不同内容为 409。丢包后重试只产生一个作业，认领一次后为 done，拒绝再次认领。 | 433–465、507–541 |
| 暂停 | view + tasks。旧修订返回 412，重复仍拒绝。有效请求查到 done，目标已暂停，原队列项不能认领。 | 483–541 |
| 继续 | view + tasks。从已暂停状态提交，先查到 accepted，原作业失效，新作业仅认领一次，回执转 done。 | 543–562 |
| 接手 | view + tasks。单独从暂停状态提交接手配置，丢响应后查键及重试，只有新作业能认领一次，最终为 done。 | 543–570 |
| Codex 账号 | view + accounts。逐项验证下移、上移、停用、确认停用最后账号、启用，核对 done、修订和最终顺序或开关。未确认末账号、旧修订均拒绝。 | 572–615 |
| 模型与档位 | view + accounts。用合成 GPT 配置保存选择，查到 done，验证档位与修订变化。旧修订连续提交被拒，文件字节保持相同。 | 651–689 |
| 用量刷新 | view + accounts。Codex、Gemini 分别校验缺权拒绝。丢包后查到 done，原键重试后合成回调各一次。新键过快刷新为 429，等待 15 秒。 | 691–732 |
| 主动解绑 | 已激活且具有有效查看会话。候选和过期令牌均不能解绑。成功确认用 204，解绑后不再有原设备可查的业务回执。丢弃确认并重放旧请求只得到关闭，绑定仍为空。 | 734–768，另见上述原路由撤销用例 |

初次保存失败时，派发无队列项、配置无修改。模拟配置已变更而最终回执保存失败时，原键读到 uncertain，重试后只移动一次，操作记录只有一条。见新增业务测试第 617–649 行。

D:\harness\src-tauri\src\mobile_access\server.rs 第 323–432、506–696 行先校验对应权限，再用设备和请求键查重。配置先登记意图再修改。D:\harness\src-tauri\src\runner\mobile.rs 第 844–903、978–1069 行在保存任务和回执后交付作业，拿到会话锁后复核授权与状态。D:\harness\src-tauri\src\mobile_access\server.rs 第 119–145 行检查服务代次、有效路由、设备及权限，解释了撤权与普通重拨的不同结果。

### 手机端和旧局域网

- D:\harness\src-tauri\src\mobile_protocol.rs 第 362–496 行与 D:\harness\src-tauri\src\mobile_access\server.rs 第 843–949、1046–1071 行将类型化查询映射到原路由。D:\harness\src-tauri\src\remote_tls\phone.rs 第 205–253、430–495 行核对请求号、实例、设备回执范围与版本。短令牌过期时只读可换票重查一次。过期写入和解绑均未自动重发。重连后服务限频仍返回 429 和 60 秒等待。
- D:\harness\src\mobile\Control.tsx 第 61–138、165–198 行和 D:\harness\src\mobile\AccountScreen.tsx 第 102–180、213–215 行按实例和设备区分未决键。提交前保存键和最小引用，正文仅在内存中。404 保留待核实状态。手动重试要求仍有原内容、修订和原键。页面卸载或进程退出后原文丢失时只能继续查证。D:\harness\src\mobile\TaskScreen.tsx 第 68–160 行在远程初次校验前禁写，失联或切后台清除远程任务数据。页面判断经源码与类型检查，未做真机交互。
- D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\ConnectionPlugin.kt 第 174–227、266–280 行按记录版本分支。远程成功直接返回，异常进入错误处理。D:\harness\src-tauri\src\mobile_access\mod.rs 第 218–225 行和 D:\harness\src-tauri\src\mobile_access\remote.rs 第 933–945 行互斥启用两种入口。未见远程失败自动转私网。
- Git 对比确认 D:\harness\src-tauri\src\android_connection.rs、D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\TaskRoute.kt、D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\DesktopLink.kt 和 D:\harness\src-tauri\src\runner\mobile.rs 未改。共享路由有适配，旧 HTTPS 的五字段元数据、证书拒绝、配对换票、条件读取、越权拒绝、并发同键派发一次、查回执和解绑回归均通过。

### 本轮实测

**135 项通过，最终 0 失败。** 下表为去重计数。Rust 测试程序及 Windows JNI 库沿用原项目产物，已核对 SHA-256 和被审源码差异。本轮重新编译 JVM 测试和 Android 插件，未重编 Rust、未构建 APK。

| 检查 | 结果 |
|---|---|
| Rust 手机相关测试 | 106 通过，195 项过滤。含上述 20 项专项、旧 HTTPS、内存路由、权限、认领、代理和身份回归。 |
| Windows JNI、Kotlin、回环 WSS、Wrangler 本地 Room | 2 通过，134.57 秒。61、121 秒桌面仍在线，未批准旧码失效。只读设备读取任务和 304 成功，派发、账号、模型和目录均拒绝。模拟候选保存失败，原设备保留。有权设备读取脱敏账号，发送含 24,000 字符要求的分片派发，查回执并原键重试，桌面断言恰好一个作业、一条回执。中继重启拒绝旧代次，离线返回 503，无离线投递。 |
| JVM JUnitCore | 19 通过。含原鉴权、路由、代理、远程状态映射、UTF-8 字节上限和等待时间。 |
| Node | Worker 6 通过，手机用量展示 2 通过。 |
| 编译和静态检查 | Android 6 个插件文件直编通过。TypeScript 5.9.3 根据项目配置检查 14 个输入，0 条诊断。11 个 Rust 文件格式检查和被审提交空白检查均通过。 |

仅使用合成账号、仓库模型样例、内存身份和原测试夹具。保存、队列和远程用量回调在测试中替换，生产审计关闭，旧路径用量测试使用空账号夹具。实际回环用内存证书及本机端口，测试子进程仅保留必要环境。没有传入正式凭据、写入生产状态、调用真实模型、用量或邮件服务。

首次本地中继和 Node 用量测试均因子进程启动受限报 spawn EPERM，获准后相同命令复跑通过。首次 TypeScript 缓存读取只识别 package 目录，漏读 React 类型声明。按实际归档顶层目录读取后，原项目配置检查通过。未改测试、断言、项目配置，未清表。

<details>
<summary>复测命令与产物</summary>

~~~powershell
Set-Location -LiteralPath 'D:\harness'
git diff --check 6d32984 41851e5
git diff --name-status 6d32984 41851e5
$ErrorActionPreference='Stop'
$t='D:\harness\src-tauri\target\debug\build\harness\0451217b166baae4\out\harness_lib-0451217b166baae4.exe'
$dll='D:\harness\src-tauri\target\debug\harness_lib.dll'
Get-FileHash -LiteralPath $t,$dll
& $t remote_reads_ remote_token_expiry remote_downgrade unactivated_cannot remote_identity_limits remote_version_denial --test-threads=1
if($LASTEXITCODE){exit $LASTEXITCODE}
foreach ($name in 'remote_dispatch_loss','remote_pause_loss','remote_resume_loss','remote_takeover_loss','remote_account_move','remote_model_save','remote_usage_loss','remote_expired_writes') {
 & $t $name --test-threads=1
 if($LASTEXITCODE){exit $LASTEXITCODE}
}
& $t remote_desktop_redial remote_receipt_lookup remote_revoke_retire remote_router_preserves remote_save_failure --test-threads=1
if($LASTEXITCODE){exit $LASTEXITCODE}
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
if (Test-Path -LiteralPath $out) {throw 'Existing output'}
java -cp $cp org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect -jvm-target 1.8 -classpath $cp -d $out $sources
if ($LASTEXITCODE) {exit $LASTEXITCODE}
java -cp $env:RELAY_TEST_CP org.junit.runner.JUnitCore com.harness.mobile.ConnectionAuthTest com.harness.mobile.TaskRouteTest com.harness.mobile.RelayLinkTest
if ($LASTEXITCODE) {exit $LASTEXITCODE}
& $t mobile_access::relay::tests::local_ --ignored --nocapture --test-threads=1
if ($LASTEXITCODE) {exit $LASTEXITCODE}
& $t mobile --skip 'mobile_access::relay::tests::local_' --test-threads=1
if ($LASTEXITCODE) {exit $LASTEXITCODE}
node --experimental-strip-types 'D:\harness\relay\worker.test.mjs'
if ($LASTEXITCODE) {exit $LASTEXITCODE}
node --experimental-strip-types --test 'D:\harness\src\mobile\usageWindows.test.mjs'
if ($LASTEXITCODE) {exit $LASTEXITCODE}
$sdk = "$env:LOCALAPPDATA\Android\Sdk\platforms\android-37.0\android.jar"
$tauri = "$env:USERPROFILE\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\tauri-2.12.7\mobile\android\build\intermediates\compile_library_classes_jar\debug\bundleLibCompileToJarDebug\classes.jar"
$libs = Get-ChildItem "$env:USERPROFILE\.gradle\caches\9.6.1\transforms" -Recurse -File -Filter classes.jar | Where-Object {$_.Directory.Parent.Name -in @('activity-1.10.1','appcompat-1.7.1','core-1.13.1','fragment-1.5.4','lifecycle-runtime','lifecycle-viewmodel','lifecycle-viewmodel-savedstate','savedstate','zxing-android-embedded-4.3.0','drawerlayout-1.1.1','customview-1.1.0')}
$deps=Get-ChildItem $cache -Recurse -File -Filter *.jar | Where-Object Name -in 'core-3.4.1.jar','lifecycle-common-jvm-2.10.0.jar','collection-1.1.0.jar'
$androidCp = (@($cp,$sdk,$tauri)+$libs.FullName+$deps.FullName) -join ';'
$files = foreach ($name in 'ConnectionPlugin','DesktopLink','ConnectionAuth','TaskRoute','RelayLink','RemotePair') { "$src\main\java\com\harness\mobile\$name.kt" }
java -cp $cp org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect -jvm-target 1.8 -classpath $androidCp -d D:\harness\src-tauri\target\relay-jvm\android $files
if ($LASTEXITCODE) {exit $LASTEXITCODE}
"Android K2 compiler passed. Inputs $($files.Count)"
$rustDir='D:\harness\src-tauri\src'
$rustFiles='mobile_access\mod.rs','mobile_access\remote.rs','mobile_access\relay_tests.rs','mobile_access\remote_tests.rs','mobile_access\remote_business_tests.rs','mobile_access\server.rs','mobile_access\server_tests.rs','mobile_access\settings.rs','mobile_protocol.rs','remote_tls.rs','remote_tls\phone.rs' | ForEach-Object {Join-Path $rustDir $_}
rustfmt --edition 2021 --config skip_children=true --check $rustFiles
~~~

运行测试时在单次 PowerShell 进程中仅保留系统路径、用户目录、临时目录和 Java 运行所需变量，再设置上面的两个测试变量。没有修改系统或用户环境配置。测试程序 SHA-256 为 1F079D504810BF9B96BAFA04678D9FC4F17B8D9CE91A7292DBD119B18E8B2E9A，JNI 库为 C2540E191C36DEFC85D6B08770EB8D9A51C855C9921D2A3A38756F4A985B2B7C。

</details>

<details>
<summary>前端类型检查命令</summary>

D:\harness\node_modules 在复审开始时已清理。使用现有 TypeScript 编译器 API 读取 D:\harness\tsconfig.json，按 D:\harness\package-lock.json 校验本机 npm 缓存并直接读取依赖声明，未安装依赖或生成文件。

~~~powershell
Set-Location -LiteralPath 'D:\harness'
$tsCheck = @'
const fs=require('node:fs'), path=require('node:path'), crypto=require('node:crypto')
const ts=require(process.env.LOCALAPPDATA+'/npm-cache/_npx/a322a253dbd59f36/node_modules/typescript')
const tar=require(path.join(path.dirname(process.execPath),'node_modules/npm/node_modules/tar'))
const lock=require('./package-lock.json').packages
if (ts.version!==lock['node_modules/typescript'].version) throw Error('Version mismatch')
const files=new Map(), dirs=new Set(), normalize=p=>path.resolve(p).toLowerCase()
for(const [name,pkg] of Object.entries(lock)){
 if(!name || !pkg.integrity || name.endsWith('typescript') || /node_modules\/(@esbuild\/|@rollup\/|@tauri-apps\/cli|@swc\/)/.test(name)) continue
 const [algo,hash]=pkg.integrity.split('-'), key=Buffer.from(hash,'base64').toString('hex')
 const f=path.join(process.env.LOCALAPPDATA,'npm-cache','_cacache/content-v2',algo,key.slice(0,2),key.slice(2,4),key.slice(4))
 if(!fs.existsSync(f))continue
 const buffer=fs.readFileSync(f)
 if(crypto.createHash(algo).update(buffer).digest('hex')!==key) throw Error('Hash mismatch '+name)
 tar.t({file:f,sync:true,onReadEntry:entry=>{
   if(!entry.path.includes('/')||!/(?:\.d\.[cm]?ts|\/package\.json)$/.test(entry.path))return
   const filename=normalize(path.join(name,entry.path.slice(entry.path.indexOf('/')+1))), parts=[]
   entry.on('data',d=>parts.push(d))
   entry.on('end',()=>files.set(filename,Buffer.concat(parts).toString()))
   for(let parent=path.dirname(filename);parent.startsWith(normalize('node_modules'));parent=path.dirname(parent)) dirs.add(parent)
 }})
}
const config=ts.readConfigFile('tsconfig.json',ts.sys.readFile)
const parsed=ts.parseJsonConfigFileContent(config.config,ts.sys,process.cwd())
const host=ts.createCompilerHost(parsed.options)
const originalRead=host.readFile, originalFile=host.fileExists, originalDir=host.directoryExists, originalGetSource=host.getSourceFile
host.fileExists=p=>files.has(normalize(p))||originalFile(p)
host.readFile=p=>files.get(normalize(p))??originalRead(p)
host.directoryExists=p=>dirs.has(normalize(p))||originalDir(p)
host.getSourceFile=(p,v,...args)=>files.has(normalize(p))?ts.createSourceFile(p,files.get(normalize(p)),v):originalGetSource(p,v,...args)
const program=ts.createProgram(parsed.fileNames,parsed.options,host)
const errors=[...parsed.errors,...ts.getPreEmitDiagnostics(program)]
console.log('TypeScript',ts.version,'project',process.cwd(),'inputs',parsed.fileNames.length,'cached declaration/package files',files.size,'diagnostics',errors.length)
if(errors.length){console.log(ts.formatDiagnostics(errors.slice(0,10),host));process.exitCode=1}
'@
$tsCheck | node -
if($LASTEXITCODE){exit $LASTEXITCODE}
~~~

</details>

### 清理和工作树

清理前核对绝对路径、Git 跟踪、进程路径、文件独占访问、链接和发布附件。未发现跟踪文件、占用、重解析点或待归档发布附件。仅删除 D:\harness\src-tauri\target\relay-jvm 下本次编译的 41 个 class、2 个 kotlin_module 文件及空目录。其余 35 个含文件的目录各有硬链接，均保留。逐项对比，残留路径与 D:\harness\t288-remote-step4-mobile-business.md 第 128–183 行清单完全相同。下表按文件目录项计字节，包含硬链接。

| 绝对路径 | 清理前 | 清理后 | 残留 |
|---|---:|---:|---|
| D:\harness\src-tauri\target | 7,507,182,136 | 7,506,922,845 | 2,278 个文件，其中 943 个有硬链接 |
| D:\harness\target | 0 | 0 | 不存在 |
| D:\harness\node_modules | 0 | 0 | 不存在 |
| D:\harness\dist | 0 | 0 | 不存在 |

清理后两份 Rust 产物哈希相同。再次运行 & $t mobile --skip 'mobile_access::relay::tests::local_' --test-threads=1 --quiet，106 项通过。用 node --experimental-strip-types 分别直接运行 D:\harness\relay\worker.test.mjs 和 D:\harness\src\mobile\usageWindows.test.mjs，6 项和 2 项通过。再次检查 TypeScript，0 条诊断。JVM 和中继闭环在清理前完成。

复审前后核对 SHA-256，D:\harness\AGENTS.md 的原有修改、39 份未跟踪历史报告、D:\harness\src-tauri\gen\schemas\android-schema.json 及 D:\harness\src-tauri\gen\schemas\mobile-schema.json 均保持原样。D:\harness\relay\.wrangler 是原项目已有的中继测试状态，本次回环更新了其中 3 个文件，另产生 24 个本地状态文件，无既有文件删除。以上均排除在本轮提交外。

### 偏离与证据边界

功能范围无偏离。第 4 步本地验收通过。未另建环境、工程或数据库，未注册账号、部署公网、试点、发布、安装、操作真机或移除旧入口。实际测试止于合成保存、入队与认领，不代表生产任务执行、完整 Android 界面或第 5 步切网和延迟已验收。

## agent 自己加的

无。
