# T286 手机远程连接第 2 步代理补修提交后复审

## 提示词要求的

~~~json
{"verdict":"通过","reason":"已复现旧版分协议代理误直连的选址结果。补修后分协议和仅 HTTPS 两种配置都只向 HTTPS 代理发出 CONNECT，10 组无效配置全部返回 Failure::Proxy，四个端口均未收到连接。例外、407、双端失败计时、旧局域网和本地 WSS 闭环均通过。"}
~~~

2026-12-18。被审提交为 e333d60b2fe7c552ecc44cfe1dfcfcfbec5d43d2，基线为 48656e8fac3cc1ebaec49662af5d68125d0e7e0f。依据 D:\harness\t285-remote-step2-relay.md、D:\harness\t285-remote-step2-relay-review.md 和 D:\harness\t283-remote-connection-plan.md 第 51–52、158 行。原提交内的审查记录可从 Git 查阅。本轮独立运行测量与回归，只更新本报告。结论限第 2 步本机合成探测。

### 旧版复现与选址核对

从两个 Git 版本的 D:\harness\src-tauri\src\mobile_access\relay.rs 提取 Endpoint::proxy，将旧方法改名后同进程调用。代理变量仅影响测量进程。旧方法使用实际 Matcher::from_system，新方法的注册表读取接口用内存值代替，保留原选择和例外匹配代码。未写系统设置。

| 输入 | 48656e8 | e333d60 |
|---|---|---|
| 127.0.0.1:8123 | 127.0.0.1:8123 | 127.0.0.1:8123 |
| http=127.0.0.1:8122;https=127.0.0.1:8123 | Ok(None) | 127.0.0.1:8123 |
| https=127.0.0.1:8123 | 主机错误地含有 https= | 127.0.0.1:8123 |
| http=127.0.0.1:8122;https=127.0.0.1:bad | Ok(None) | Err(Proxy) |

另去掉 HTTPS_PROXY 和 NO_PROXY，模拟 ProxyEnable 为 1，设置 ALL_PROXY 指向 8124。ProxyServer 分设时选中 8123，缺失或端口为 bad 时都报 Proxy。设置 HTTPS_PROXY 后改选 8125。ProxyOverride 的分号列表中，子域通配和大小写不同的完整主机加 443 命中。仅父域、仅更深子域通配或 444 端口均未命中。

被审版本第 159–280、362–437 行按 HTTPS_PROXY、启用的手动 ProxyServer、ALL_PROXY 顺序选址。分协议时只取唯一的 https 项，使用 HTTP CONNECT 建隧道。对无例外且已选中的配置，解析、拨号或 CONNECT 失败会直接返回，直连分支只在选址返回 Ok(None) 时可达。Windows 注册表接口来自原锁文件中的 windows-registry 0.6.1。

### 四个独立监听端的拨号记录

Node 在 127.0.0.1 分别监听 HTTP 代理 14413、HTTPS 代理 14414、模拟直连目标 14415、ALL_PROXY 14416。逐组启动首轮 Rust 测试程序，运行 D:\harness\src-tauri\src\mobile_access\relay_tests.rs 第 117–225 行的系统代理子进程分支。子进程走实际 Proxy::System，用 HTTPS_PROXY 注入配置。父进程核对每次连接、完整 CONNECT 请求和子测试通过数。16 组均符合预期，不重复计入仓库测试总数。

| 输入 | 组数 | 实际连接及结果 |
|---|---:|---|
| 单地址、分协议、仅 https、混合大小写与空白加尾分号 | 4 | 每组仅 14414 一次。请求行为 CONNECT relay.probe.invalid:443 HTTP/1.1，Host 为 relay.probe.invalid:443。回复 200 后 peer_addr 一致 |
| 分协议，等待 70 毫秒后同包返回 407 和正文 | 1 | 仅 14414 一次。返回 ProxyAuth，累计耗时至少 10 毫秒的断言通过 |
| 分协议，NO_PROXY 为 other.invalid,probe.invalid | 1 | 仅 14415 一次，未发 CONNECT |
| 坏端口、空值、重复 HTTPS、只有 HTTP、65536 端口、0 端口、SOCKS5、HTTPS 代理协议、空主机、带凭据地址 | 10 | 全部返回 Failure::Proxy，四个端口均无连接 |

### 耗时诊断

D:\harness\src-tauri\src\mobile_access\relay.rs 第 514–542 行在连接入口启动单调时钟，ConnectFailure 保留失败阶段与累计耗时，包括超时路径。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RelayLink.kt 第 36–64、83–92 行在选择代理前计时，后续 Probe 沿用起点。D:\harness\src-tauri\gen\android\app\src\test\java\com\harness\mobile\RelayLinkTest.kt 第 23–40 行等待 25 毫秒后令选择器抛错，验证 PROXY 和至少 10 毫秒，最后恢复选择器。

T285 指出的两处丢失耗时问题已补齐。此处只验证到失败时的累计耗时，极快失败按毫秒取整仍可能为 0。未分别测量每个子阶段，也未逐一注入全部 DNS、TLS、Upgrade 失败。

### 回归命令和结果

四组共 94 项通过，最终 0 失败。以下命令沿用 D:\harness\t286-remote-step2-proxy-repair.md 中的本机缓存配置。

| 测试 | 结果 |
|---|---|
| Rust mobile | 73 通过，1 项闭环另跑，193 项过滤。含分协议选址、实际拨号、两项显式 407、原 HTTPS 配对、错证拒绝、换票、条件读取、解绑、Windows 重启身份和内存路由 |
| local_wss | 1 通过。错证、坏票、离线、换代和撤销均按预期拒绝。重启后手机离线 503 耗时 689 毫秒，重新登记后回声 544 毫秒，RTT 36 毫秒。停机后用 node --input-type=module - 只读检查唯一 Room 的 _cf_KV，只有 generation，值为 3 |
| JVM | 16 通过，包含原鉴权与路由 13 项、RelayLink 3 项 |
| Worker | 4 通过，覆盖验票、同房转发、状态重建、失效与错误帧 |
| 静态检查 | TypeScript、rustfmt、Git 空白检查通过。清理后复跑 Node 4 项与静态检查通过，格式复查从 Git 读取被审版本 |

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
cargo test --manifest-path D:\harness\src-tauri\Cargo.toml --locked --offline --no-default-features --lib mobile_access::relay::tests::local_wss -- --ignored --nocapture
& 'D:\harness\src-tauri\target\debug\build\harness\518441b20ba4f1e0\out\harness_lib-518441b20ba4f1e0.exe' --exact mobile_access::relay::tests::local_wss --ignored --nocapture
node --experimental-strip-types 'D:\harness\relay\worker.test.mjs'
if ($LASTEXITCODE) {exit $LASTEXITCODE}
$types = "$env:LOCALAPPDATA\npm-cache\_npx\51a813340f790e87\node_modules\@cloudflare\workers-types\index.d.ts"
node "$env:LOCALAPPDATA\npm-cache\_npx\a322a253dbd59f36\node_modules\typescript\bin\tsc" --noEmit --strict --skipLibCheck --target ES2022 --lib ES2022 --module ESNext $types D:\harness\relay\worker.ts
if ($LASTEXITCODE) {exit $LASTEXITCODE}
rustfmt --edition 2021 --check --config skip_children=true D:\harness\src-tauri\src\mobile_access\mod.rs D:\harness\src-tauri\src\mobile_access\relay.rs D:\harness\src-tauri\src\mobile_access\relay_tests.rs
if ($LASTEXITCODE) {exit $LASTEXITCODE}
git -C D:\harness diff --check 48656e8 e333d60
~~~

首次用 Cargo 单跑 local_wss 时，Wrangler 启动 esbuild 遇到 spawn EPERM。获准后指定首轮 mobile 输出的测试程序运行同一用例。独立监听脚本初次启动子进程也遇到 EPERM，获准后自动查到的历史程序只匹配 0 项，脚本断言拦下。等待首轮编译完成并明确指定 518441b20ba4f1e0 后，16 组各匹配并通过 1 项。未清表、修改测试或放宽断言。保留 imap-proto 0.10.2 兼容性与 Node SQLite 实验性提示。

<details>
<summary>独立复现命令，使用原工程生成的依赖和程序</summary>

以下命令在完成首轮 mobile 和 JVM 编译后、清理前运行。程序文件名取本轮 Cargo 输出。

~~~powershell
$ErrorActionPreference='Stop'
Set-Location -LiteralPath D:\harness\src-tauri\target\debug\build
$files=Get-ChildItem -LiteralPath $PWD.Path -Recurse -File | Where-Object Extension -In '.dll','.rlib','.rmeta'
$paths=$files.DirectoryName | Sort-Object -Unique | ForEach-Object { '-L'+[IO.Path]::GetRelativePath($PWD.Path,$_) }
$libs=foreach($name in 'hyper_util','hyper','axum'){ $lib=@($files | Where-Object Name -like "lib$name-*.rlib");if($lib.Count -ne 1){throw $name};'--extern';"$name=$($lib[0].FullName)" }
$old=git -C D:\harness show 48656e8:src-tauri/src/mobile_access/relay.rs
$s=git -C D:\harness show e333d60:src-tauri/src/mobile_access/relay.rs
$bin='D:\harness\src-tauri\target\relay-jvm\review_selection.exe'
$body=@(
'mod probe {'
'use hyper_util::client::proxy::matcher::Matcher;'
$s[30]; $s[34..50]; $s[152..279]; $s[338..345];$s[361..387]
($old[238..259] -replace 'fn proxy\(', 'fn old_proxy(')
'}'
@'
mod windows_registry {
    pub struct Key;
    pub const CURRENT_USER:Key=Key;
    pub struct Error;
    pub struct Code(pub i32);
    impl Error {pub fn code(&self)->Code {Code(0x80070002u32 as i32)}}
    impl Key {
        pub fn open(&self,_:&str)->Result<Key,Error>{Ok(Key)}
        pub fn get_u32(&self,name:&str)->Result<u32,Error>{assert_eq!(name,"ProxyEnable");Ok(1)}
        pub fn get_string(&self,name:&str)->Result<String,Error>{std::env::var(format!("TEST_{name}")).map_err(|_|Error)}
    }
}
pub fn check(){
 use std::env::{set_var as put,remove_var as clear};
 clear("REQUEST_METHOD");put("ALL_PROXY","");put("NO_PROXY","excluded.invalid");
 let e=Endpoint{host:"relay.probe.invalid".into(),proxy:Proxy::System};
 let expected=Ok(Some(("127.0.0.1".to_string(),8123)));
 let split="http=127.0.0.1:8122;https=127.0.0.1:8123";
 for v in ["127.0.0.1:8123",split,"https=127.0.0.1:8123","http=127.0.0.1:8122;https=127.0.0.1:bad"] {
  put("HTTP_PROXY",v);put("HTTPS_PROXY",v);let old=e.old_proxy();let new=e.proxy();
  println!("{v} => {old:?} / {new:?}");
  if v==split {assert_eq!(old,Ok(None))}
  if v.ends_with("bad"){assert_eq!(new,Err(Failure::Proxy))}else{assert_eq!(new,expected)}
 }
 clear("HTTP_PROXY");clear("HTTPS_PROXY");clear("NO_PROXY");put("ALL_PROXY","127.0.0.1:8124");
 clear("TEST_ProxyOverride");clear("TEST_ProxyServer");
 assert_eq!(e.proxy(),Err(Failure::Proxy));
 put("TEST_ProxyServer","http=127.0.0.1:8122;https=127.0.0.1:bad");assert_eq!(e.proxy(),Err(Failure::Proxy));
 put("TEST_ProxyServer",split);assert_eq!(e.proxy(),expected);
 put("HTTPS_PROXY","127.0.0.1:8125");assert_eq!(e.proxy(),Ok(Some(("127.0.0.1".to_string(),8125))));clear("HTTPS_PROXY");
 for (v,skip) in [("other.invalid;*.probe.invalid",true),("RELAY.PROBE.INVALID:443",true),("*.relay.probe.invalid",false),("probe.invalid",false),("relay.probe.invalid:444",false)]{
 put("TEST_ProxyOverride",v);let r=e.proxy();println!("override {v} => {r:?}");
 if skip{assert_eq!(r,Ok(None))}else{assert_eq!(r,expected)}
 }
 println!("manual settings OK");
}
}
fn main(){probe::check()}
'@
) -join [Environment]::NewLine
$body | rustc --edition=2021 -A dead_code -C debuginfo=0 @libs @paths -o $bin -
if ($LASTEXITCODE) {exit $LASTEXITCODE}
& $bin
if ($LASTEXITCODE) {exit $LASTEXITCODE}
~~~

~~~powershell
$ErrorActionPreference='Stop'
$exe=@(Get-ChildItem -LiteralPath D:\harness\src-tauri\target\debug -File -Recurse -Filter 'harness_lib-518441b20ba4f1e0.exe')
if($exe.Count -ne 1){$exe.FullName;throw 'test exe'}
$env:REVIEW_EXE=$exe[0].FullName
@'
import {createServer} from 'node:net';
import {spawn} from 'node:child_process';
import {once} from 'node:events';
import assert from 'node:assert/strict';
const host='relay.probe.invalid', local='127.0.0.1';
const servers=[], targets=[];
let received=[],headers=[], mode;
for (let i=0;i<4;i++) {
 const s=createServer(c=>{
  received.push(i);
  c.on('error',()=>{});
  if(i!==1){c.end();return}
  let buf='';
  c.on('data',d=>{
    buf+=d.toString();
    if(!buf.includes('\r\n\r\n'))return;
    headers.push(buf);
    if(mode==='407')setTimeout(()=>c.end('HTTP/1.1 407 Auth Required\r\nContent-Length: 4\r\n\r\nbody'),70);
    else c.end('HTTP/1.1 200 OK\r\n\r\n');
  })
 });
 s.listen(0,local); await once(s,'listening'); servers.push(s); targets.push(local+':'+s.address().port);
}
console.log(targets);
const [http,https,direct,fallback]=targets, split='http='+http+';https='+https;
const cases=[
 ['single',https], ['split',split], ['https','https='+https],
 ['upper',' HTTPS = http://'+https+'/ ; http='+http+';'],
 ['407',split], ['bypass',split],
 ...['http='+http+';https=127.0.0.1:bad','https=', 'https='+https+';HTTPS='+http, 'http='+http, 'https=127.0.0.1:65536', 'https=127.0.0.1:0','https=socks5://'+https,'https=https://'+https,'https=:'+https.split(':')[1],'https=http://u:p@'+https].map(x=>['invalid',x])
];
try {
 for(const [name,value] of cases){
  mode=name;received=[];headers=[];
  const env={...process.env,HTTPS_PROXY:value,HTTP_PROXY:http,ALL_PROXY:fallback,NO_PROXY:name==='bypass'?'other.invalid,probe.invalid':'other.invalid',RELAY_TEST_CASE:name,RELAY_TEST_PEER:https,RELAY_TEST_DEST:direct};
  const p=spawn(process.env.REVIEW_EXE,['--exact','mobile_access::relay::tests::windows_system_proxy_dials_only_the_selected_listener','--nocapture'],{env,windowsHide:true,timeout:10000});
  let out='';for(const f of [p.stdout,p.stderr]) f.on('data',d=>out+=d.toString());
  const [code]=await once(p,'close');
  await new Promise(r=>setTimeout(r,30));
  console.log(name,value,received,code);
  assert.equal(code,0,out);assert.match(out,/1 passed/);
  const want=name==='invalid'?[]:name==='bypass'?[2]:[1];
  assert.deepEqual(received,want);
  assert.deepEqual(headers,want[0]===1?['CONNECT '+host+':443 HTTP/1.1\r\nHost: '+host+':443\r\n\r\n']:[]);
 }
 console.log(cases.length,'passed');
}finally{for(const s of servers)s.close()}
'@ | node --input-type=module -
exit $LASTEXITCODE
~~~

</details>

### 清理、范围与偏离

核对绝对路径、Git 跟踪、链接、进程、发布附件和待清理文件的独占读取后，删除本轮专用的 59 个生成文件。以下为清理前后两次实测，其他构建仍在写入共用目录。

| 路径 | 清理前字节 | 清理后字节 | 处理 |
|---|---:|---:|---|
| D:\harness\src-tauri\target\relay-jvm | 15,026,081 | 0 | 清理 20 个文件 |
| D:\harness\relay\.wrangler | 2,058,102 | 0 | 闭环和只读核对完成后清理 39 个文件 |
| D:\harness\src-tauri\target | 8,451,654,535 | 8,905,230,463 | 包含上方 JVM 目录。Cargo 和 rustc 占用，复测时有 217 个链接，跳过共用部分 |
| D:\harness\node_modules | 84,006,032 | 84,006,032 | 开工时不存在，审查未安装依赖，保留并行工作产生的目录 |
| D:\harness\target、D:\harness\dist | 0 | 0 | 两次检查均不存在 |

**偏离及证据边界**　无法保证整个工作树干净。开工已有 D:\harness\AGENTS.md 修改及 39 份未跟踪报告，逐文件 SHA-256 一致。工作期间另有并行源码和依赖修改。首轮 Cargo 在依赖变更前启动，D:\harness\src-tauri\src\mobile_protocol.rs 在编译结束前移除了两个桌面条件标记，桌面实现仍启用。D:\harness\src-tauri\src\mobile_access\relay.rs 在首轮程序生成后又发生变化。选址对照直接取自两次 Git 提交，拨号和闭环固定使用首轮程序。整套回归无法证明编译输入逐文件与被审提交一致。未还原、提交或批准并行修改，未开展第 3 步。

未另建工程、隔离环境或测试数据库。未注册、公网部署、发布或安装。未实测 Windows 注册表写入、真实代理网络、手机实机或 VPN。本轮建议 high，执行目标 xhigh，审查目标 max。实际执行模型及实际生效档位均为执行端未提供。由 GPT 单独复核，不构成跨模型独立批准。

## agent 自己加的

无。
