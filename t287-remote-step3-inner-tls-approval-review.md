# T287 · 远程连接第 3 步提交后复审

## 提示词要求的

```json
{"verdict":"通过","reason":"复跑 112 项全部通过。第 61、121 秒同一桌面连接仍在线，未批准旧码到期失效。换证不发凭据，收件前不亮码，错码不能批准。四类丢包下同一授权至多生效一次，未激活不能读写，撤销、解绑、降权后旧会话和旧路由失效。四个 Android ABI 的架构、JNI 导出和哈希前缀与编译记录一致。结论限第 3 步本地验收。"}
```

2026-12-18。审查对象为 `8a64ee12fd7cc0658e829aa7be78de9df3641839`，父提交为 `e5fdaaba3212608f30e0cbf0a01a13d593193b52`。依据 D:\harness\t283-remote-connection-plan.md 第 3.2、3.3、3.4 节及第 7 节第 3 步，核对 T283 至 T286 的交接报告和 Git 差异。T285 复审指出的分协议代理问题已由 T286 补修，本轮也复跑了代理选址和 407 回归。

**本地闭环跑通，未发现阻断第 3 步的问题。** 本轮直接跑了两项真实回环。原提交含 21 个实现、依赖和测试文件及两份报告。超出方案初列七个位置的文件用于共享协议、双端状态机、路由登记、界面提示和测试，逐项用途见 D:\harness\t287-remote-step3-inner-tls-approval.md 的“文件与范围”。本轮只更新 D:\harness\t287-remote-step3-inner-tls-approval-review.md。

### 复核结果

| 检查项 | 证据与判断 |
|---|---|
| 固定身份和换证 | D:\harness\src-tauri\src\remote_tls.rs 第 48–202 行只接受扫码 SHA-256 匹配的单张 DER 叶证书，限定逻辑 SAN、数字签名、服务器用途、自签、有效期及握手签名。双方仅协商 TLS 1.3 与 `harness-remote/2`，关闭早期数据、会话缓存和恢复票，要求完整握手。实测另一台临时桌面替换证书时，扫码、候选恢复、正式设备换票和解绑四种操作均在握手处返回错误，手机待发缓冲为空。即使指纹相符，错误 SAN、用途、过期或尚未生效、TLS 1.2、缺失或错误 ALPN 也被拒绝。 |
| 收件与对码 | D:\harness\src-tauri\src\remote_tls\phone.rs 第 209–295 行先处理 READY，完成握手后才发 PAIR_BEGIN。两个阶段事件值依次为 1 和 0。请求号匹配的 PAIR_PENDING 经内层验真并校验随机数、剩余时间后才返回事件 2。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RemotePair.kt 第 81–100 行仅该事件携码。篡改待批响应或跨握手重放均报错。另查 exporter 标签、七段有序长度前缀、取模与补零，实测两端同码，固定上下文换握手后结果发生变化。 |
| 旧码、错码和超时 | D:\harness\src-tauri\src\mobile_access\remote.rs 限制二维码内容不超过 1,024 字节，仅在中继登记 ACK 后展示，消费时校验路由、实例、一次票摘要和随机数，批准时复核原通道、请求号、确认码及绝对和单调时钟截止。D:\harness\src-tauri\src\mobile_access\remote_tests.rs 逐项覆盖换码、错误 token、错误请求号、错误确认码、拒绝、超时、断线和通道号复用。按时批准后登记重传跨过对码截止仍能成功激活。 |
| 激活和存储 | 桌面候选保存失败时不发 GRANT，激活落盘失败时不替换旧设备。手机两次写入均有成功回调，缺少回调时分别不发 ACTIVATE 和换票请求。正式槽未确认时，新通道也不能换票。下表列出各次丢包的验证依据。 |
| 未激活与撤权 | 候选即使提交正确证明也不能换票、读 meta、读任务、派发、改账号或解绑。激活后仅允许换票、身份信息及解绑，业务特性为空。撤销、移除 tasks、移除 accounts、经鉴权的解绑均清空旧通道和旧路由。迟到请求、旧槽重开及重启后重用均失败。降权保留缩减后的权限记录，旧票作废，须重新扫码。 |
| 旧入口与凭据 | D:\harness\src-tauri\src\mobile_access\storage.rs 将远程身份与旧身份分开，用当前用户 DPAPI 保护。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\DesktopLink.kt 分离正式和候选的 Keystore 别名和 AtomicFile，保存后回读。外层拒绝不会清设备凭据。旧局域网的原配对与亮码逻辑保留，收件前不亮码限定远程 v2。旧 HTTPS 服务、旧测试、业务认领和 Android 的命令白名单与基线无差异。 |

### 丢包、断线与落盘顺序

| 故障 | 判断依据 |
|---|---|
| 登记 ACK 丢失 | D:\harness\src-tauri\src\mobile_access\remote.rs 第 173–222、286–298 行逐字节比对登记快照，取走待发结果后才回包。第 700–718 行在断线时丢弃对应回包。复用相同通道号的连接拿不到旧 GRANT。 |
| GRANT 丢失 | 第 458–475 行先保存候选，旧设备仍在正式记录内。丢弃 GRANT 或手机未完成候选保存时均没有 ACTIVATE，候选到期后旧设备号不变。 |
| ACTIVATE 丢失 | 第 514–534 行在校验授权号、设备号、凭据、路由和期限后才替换设备。丢包后桌面仍有旧设备，用手机已保存的候选重连可完成首次激活。 |
| ACTIVE 丢失 | 第 498–513 行先查已生效记录。D:\harness\src-tauri\src\mobile_access\remote_tests.rs 第 179–221 行分别重建桌面，在原候选期限后再次核实，注入保存必失败的回调仍收到相同 ACTIVE。设备号、授权号、路由及摘要均未变。 |

D:\harness\src-tauri\src\mobile_access\remote_tests.rs 的新增用例连续丢弃正式槽登记 ACK，在第 2、4、6 秒收到与原登记相同的字节，第 8 秒返回等待核实。中途无令牌。重建桌面后手机收到 ACTIVE，模拟正式记录保存失败而不回调，确认没有换票请求。使用原候选再连成功，桌面正式记录逐字节不变。关闭服务后代次增加 1，连接、正式设备、候选和设备槽全部清空。

用 `javap -classpath D:\harness\src-tauri\target\relay-jvm\android-review.jar -s -c -p com.harness.mobile.Vault` 复核本轮直编的字节码。远程写入在偏移 153 调用 FileDescriptor.sync，162 调用 AtomicFile.finishWrite，191–195 回读并比对密文。异常分支在 176 调用 failWrite。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\ConnectionPlugin.kt 第 183–203 行先保存候选，再在收到 ACTIVE 后写正式记录并清候选。外层路由拒绝无权清除正式记录。

另用 `node --experimental-strip-types --input-type=module` 通过标准输入调用 D:\harness\relay\worker.ts 的 Room。用内存套接字、合成时间和同一代次的两个槽，每个事件重建 Room。三种场景均通过，不计入 112 项。

1. 第 119 秒激活槽和旧设备都能转发，第 120 秒激活槽到期，迟到数据不转发，重入返回 403，旧设备仍可用。
2. 第 119 秒重复提交同一升为正式槽的快照，第 121 秒原激活通道仍可用，旧设备通道已关闭，旧票重入返回 403。
3. 同时存在正式和激活槽时直接清空，或激活后再清空。两次发送相同的空快照，旧帧都无法转发，两张旧票重入均返回 403。

### 编译证据

本轮对现存的四份 Android 调试库分别运行 `Get-FileHash -LiteralPath $so` 和 `C:\Users\22364\AppData\Local\Android\Sdk\ndk\29.0.14206865\toolchains\llvm\prebuilt\windows-x86_64\bin\llvm-readelf.exe -h -n --dyn-syms $so`。架构与路径对应，Android 标识均以 `18 00 00 00 72 32 39 00` 开始，对应 API 24、NDK r29。四个动态符号表均将 `Java_com_harness_mobile_RemotePair_step` 列为第 13 节的已定义全局函数。用 `javap -classpath D:\harness\src-tauri\target\relay-jvm\android-review.jar -s -p com.harness.mobile.RemotePair` 确认私有原生方法签名为 `(I[B)[B`，与 D:\harness\src-tauri\src\remote_tls\phone.rs 第 435–456 行一致。

| 文件 | 实际 ELF | SHA-256 前 16 位 |
|---|---|---|
| D:\harness\src-tauri\target\aarch64-linux-android\debug\libharness_lib.so | ELF64 AArch64 | D57A3291FB0BD339 |
| D:\harness\src-tauri\target\armv7-linux-androideabi\debug\libharness_lib.so | ELF32 ARM | EC5BE322F4727F6B |
| D:\harness\src-tauri\target\i686-linux-android\debug\libharness_lib.so | ELF32 Intel 80386 | 0E958129879F091C |
| D:\harness\src-tauri\target\x86_64-linux-android\debug\libharness_lib.so | ELF64 x86-64 | FFF298CEA50E3F30 |

### 本轮运行的命令和结果

Rust 测试程序 `$test` 为 D:\harness\src-tauri\target\debug\build\harness\0451217b166baae4\out\harness_lib-0451217b166baae4.exe。程序和 D:\harness\src-tauri\target\debug\harness_lib.dll 的 SHA-256 前 16 位分别为 `0F0B1104738AC26B`、`5E358D4A79196B8A`，与执行记录一致。Rust 复用这两份产物，Kotlin 从本次受审源码直编。类路径和源文件列表沿用 D:\harness\t287-remote-step3-inner-tls-approval.md 的 PowerShell 段，JVM 输出 `$out` 设为 D:\harness\src-tauri\target\relay-jvm\review.jar，Android 输出 `$phoneJar` 设为 D:\harness\src-tauri\target\relay-jvm\android-review.jar。

| 命令 | 本轮结果 |
|---|---|
| `java -cp $cp org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect -jvm-target 1.8 -classpath $cp -d $out $sources` | JVM 源码及测试编译成功。 |
| `java -cp $cp org.jetbrains.kotlin.cli.jvm.K2JVMCompiler -no-stdlib -no-reflect -jvm-target 1.8 -classpath $androidCp -d $phoneJar $files` | Android SDK 37.0、Tauri 缓存类库，6 个 Kotlin 文件编译成功。 |
| `java -cp $env:RELAY_TEST_CP org.junit.runner.JUnitCore com.harness.mobile.ConnectionAuthTest com.harness.mobile.TaskRouteTest com.harness.mobile.RelayLinkTest` | 17 项通过。 |
| `& $test mobile` | 87 项通过，0 失败，2 项回环单跑，193 项过滤。含 14 项远程测试、旧 HTTPS 配对、错证拒绝、换票、解绑、Windows 身份重启和权限竞争回归。 |
| `& $test mobile_access::relay::tests::local_ --ignored --nocapture --test-threads=1` | 2 项通过，0 失败，133.87 秒。首次受限运行报 `spawn EPERM`，Wrangler 不能启动 esbuild。获准后原命令复跑成功，未改断言或清表。 |
| `node --experimental-strip-types D:\harness\relay\worker.test.mjs` | 6 项通过，0 失败。 |
| `git -C D:\harness -c core.safecrlf=false diff --check e5fdaab 8a64ee1` | 空白检查通过。另查两提交间的旧 HTTPS 服务和测试、任务认领及测试、手机命令白名单、Android 权限清单和旧鉴权，均无差异。 |

**计时和闭环。** 对照 D:\harness\src-tauri\src\mobile_access\relay_tests.rs 第 593–748 行与本轮输出，未批准时第 61 秒待批项不变，重复接入返回 409。第 121 秒同一桌面连接在线，待批项与扫码槽清空，原请求及六位码不能批准，旧票重入返回 401，原通道关闭。随后 OkHttp 经回环 WSS、Wrangler 本地 Room、JNI 和内层 TLS 完成对码、批准、激活、换票和只读 meta。第二次扫码注入候选保存失败，取消前后原设备不变。另一个用例重启中继后先得到离线 503，再登记后探测成功。

**本地边界。** 测试使用临时身份、回环和合成数据。远程桌面用内存 Store，手机用保存回调。子进程从空环境按白名单取值，临时票及证书走管道。测试版跳过生产审计。用 Node SQLite 只读检查 D:\harness\relay\.wrangler\state\v3\do\harness-relay-Room 的两个本轮实例，业务 KV 表都仅有 `generation`。未写生产状态，未使用正式凭据、模型或邮件回调，未接入第 4 步业务，未注册、部署、试点公网、安装、发布或操作真机。

### 清理和提交范围

清理前已核对绝对路径、Git 跟踪、进程及文件独占读取、链接和交付物。两处新目录开测前均不存在。只删除本轮生成的 2 个 JAR 和 48 个 Wrangler 文件。其余含硬链接的目录全部保留。

| 绝对路径 | 开测前字节 | 清理前字节 | 清理后字节 |
|---|---:|---:|---:|
| D:\harness\src-tauri\target | 7,425,964,392 | 7,426,078,707 | 7,425,964,392 |
| D:\harness\relay\.wrangler | 0 | 3,505,921 | 0 |
| D:\harness\target | 0 | 0 | 0 |
| D:\harness\node_modules | 0 | 0 | 0 |
| D:\harness\dist | 0 | 0 | 0 |

D:\harness\src-tauri\target\relay-jvm 已移除。D:\harness\src-tauri\target 余 2,021 个文件，含 1,089 个硬链接。逐目录复查，仍有文件的 35 处路径与 D:\harness\t287-remote-step3-inner-tls-approval.md 的“清理后复测仍含文件的 35 个目录”相同。清理后复核 Rust 测试程序和 JNI 库哈希，`& $test mobile --quiet` 再通过 87 项，Worker 再通过 6 项。依赖 JVM 类的回环只计清理前实测。

提交范围仅本审查报告。D:\harness\AGENTS.md 的既有修改、39 份未跟踪历史报告、D:\harness\src-tauri\gen\schemas\android-schema.json 和 D:\harness\src-tauri\gen\schemas\mobile-schema.json 原样保留，均不并入提交。

### 偏离与限制

功能范围无偏离。四个 ABI 核查已有编译证据，未重新交叉编译。此前 Gradle 离线依赖解析失败，本轮直接编译 Android 插件，未验证 Gradle 整包。桌面收件事件和轮询由设置页组件处理，未验证离开设置页时的可见提示。相机、Keystore 和 Android 文件系统未实机验证。

本轮为单独 GPT 会话复核，同模型复核不构成跨模型独立批准。难度建议 xhigh，执行目标 max，审查目标 max。实际执行模型与实际生效档位均为执行端未提供。

## agent 自己加的

无。
