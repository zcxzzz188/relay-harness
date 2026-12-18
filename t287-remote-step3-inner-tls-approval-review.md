# T287 · 远程连接第 3 步审查

## 提示词要求的

```json
{"verdict":"通过","reason":"四份 Android 动态库的架构与 JNI 导出符合预期。独立复跑确认换证失败时不发秘密，收件回执前不亮码，旧码、错码和超时无法批准。丢包后同一授权最多生效一次，候选不能读写，撤销、解绑与降权使旧通道和路由失效。仅覆盖第 3 步本地验收。"}
```

2026-12-18。按 D:\harness\t283-remote-connection-plan.md 第 3.2、3.3、3.4 节与第 7 节第 3 步，对照 Git `e5fdaab` 和工作区实装。审查单独读取代码、运行测试并查看编译产物。未改业务代码。

### 复核结果

| 检查项 | 证据与判断 |
|---|---|
| 固定身份和换证 | D:\harness\src-tauri\src\remote_tls.rs 第 48–202 行只接受扫码 SHA-256 匹配的单张 DER 叶证书，限定逻辑 SAN、数字签名、服务器用途、自签、有效期及握手签名。双方仅协商 TLS 1.3 与 `harness-remote/2`，关闭早期数据、会话缓存和恢复票，要求完整握手。实测另一台临时桌面替换证书时，扫码、候选恢复、正式设备换票和解绑四种操作均在握手处返回错误，手机待发缓冲为空。即使指纹相符，错误 SAN、用途、过期或尚未生效、TLS 1.2、缺失或错误 ALPN 也被拒绝。 |
| 收件与对码 | D:\harness\src-tauri\src\remote_tls\phone.rs 第 209–295 行先处理 READY，完成握手后才发 PAIR_BEGIN。两个阶段事件值依次为 1 和 0。请求号匹配的 PAIR_PENDING 经内层验真并校验随机数、剩余时间后才返回事件 2。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\RemotePair.kt 第 81–100 行仅该事件携码。篡改待批响应或跨握手重放均报错。另查 exporter 标签、七段有序长度前缀、取模与补零，实测两端同码，固定上下文换握手后结果发生变化。 |
| 旧码、错码和超时 | D:\harness\src-tauri\src\mobile_access\remote.rs 限制二维码内容不超过 1,024 字节，仅在中继登记 ACK 后展示，消费时校验路由、实例、一次票摘要和随机数，批准时复核原通道、请求号、确认码及绝对和单调时钟截止。D:\harness\src-tauri\src\mobile_access\remote_tests.rs 逐项覆盖换码、错误 token、错误请求号、错误确认码、拒绝、超时、断线和通道号复用。按时批准后登记重传跨过对码截止仍能成功激活。 |
| 丢包和保存失败 | 登记 ACK 丢失时重发相同字节，重复 ACK 不再发第二份结果。正式槽未确认时，即使新通道也不能换票。丢 GRANT 或候选保存失败后原设备保留，未发 ACTIVATE。丢 ACTIVATE 和丢 ACTIVE 分开重建桌面，手机用原记录恢复，授权编号、设备号、路由和凭据摘要不变。对已生效授权再次核实，注入必失败的保存回调仍取得 ACTIVE，排除了重复保存和换钥。桌面首次保存及激活落盘失败分别验证不发 GRANT、不替换旧设备。 |
| 未激活与撤权 | 候选即使提交正确证明也不能换票、读 meta、读任务、派发、改账号或解绑。激活后仅允许换票、身份信息及解绑，业务特性为空。撤销、移除 tasks、移除 accounts、经鉴权的解绑均清空旧通道和旧路由。迟到请求、旧槽重开及重启后重用均失败。降权保留缩减后的权限记录，旧票作废，须重新扫码。 |
| 旧入口与凭据 | D:\harness\src-tauri\src\mobile_access\storage.rs 将远程身份与旧身份分开，用当前用户 DPAPI 保护。D:\harness\src-tauri\gen\android\app\src\main\java\com\harness\mobile\DesktopLink.kt 分离正式和候选的 Keystore 别名和 AtomicFile，保存后回读。外层拒绝不会清设备凭据。旧局域网的原配对与亮码逻辑保留，收件前不亮码限定远程 v2。旧 HTTPS 服务、旧测试、业务认领和 Android 的命令白名单与基线无差异。 |

### 补充复核

D:\harness\src-tauri\src\mobile_access\remote_tests.rs 的新增用例连续丢弃正式槽登记 ACK，在第 2、4、6 秒收到与原登记相同的字节，第 8 秒返回等待核实。中途无令牌。重建桌面后手机收到 ACTIVE，模拟正式记录保存失败而不回调，确认没有换票请求。使用原候选再连成功，桌面正式记录逐字节不变。关闭服务后代次增加 1，连接、正式设备、候选和设备槽全部清空。

用 `javap -s -c -p -classpath D:\harness\src-tauri\target\relay-jvm\android com.harness.mobile.Vault` 复核重新编译的字节码。保存远程候选与正式记录时，偏移 153 调用 FileDescriptor.sync，162 调用 AtomicFile.finishWrite，191–195 回读并比对密文。写入或同步异常进入 failWrite 并向上传递。两处附加校验均受 v=2 分支控制，旧格式跳过。

### 编译证据

在清理前使用 C:\Users\22364\AppData\Local\Android\Sdk\ndk\29.0.14206865\toolchains\llvm\prebuilt\windows-x86_64\bin\llvm-readelf.exe 的 `--file-header --dyn-syms --notes` 逐一核对。四份 Android 标识均以 `18 00 00 00 72 32 39 00` 开始，对应 API 24、NDK r29。四份均含已定义的全局函数 `Java_com_harness_mobile_RemotePair_step`。Gradle 离线缺失依赖元数据，执行方改用 Android API 37、Tauri 类库和 Kotlin 编译器直编。独立查看 D:\harness\src-tauri\target\relay-jvm\android 下的 ConnectionPlugin、DesktopLink、Vault 和 RemotePair 等类，并用 `javap -s -p` 核对 RemotePair，私有原生方法签名为 `(I[B)[B`，符合 Rust 导出的参数与返回类型。

| 文件 | 实际 ELF | SHA-256 前 16 位 |
|---|---|---|
| D:\harness\src-tauri\target\aarch64-linux-android\debug\libharness_lib.so | ELF64 AArch64 | D57A3291FB0BD339 |
| D:\harness\src-tauri\target\armv7-linux-androideabi\debug\libharness_lib.so | ELF32 ARM | EC5BE322F4727F6B |
| D:\harness\src-tauri\target\i686-linux-android\debug\libharness_lib.so | ELF32 Intel 80386 | 0E958129879F091C |
| D:\harness\src-tauri\target\x86_64-linux-android\debug\libharness_lib.so | ELF64 x86-64 | FFF298CEA50E3F30 |

### 实际复跑及边界

- `D:\harness\src-tauri\target\debug\build\harness\0451217b166baae4\out\harness_lib-0451217b166baae4.exe mobile` 最终独立复跑通过 87 项，失败 0，忽略 2，过滤 193。程序 SHA-256 前 16 位为 `0F0B1104738AC26B`。包含远程 14 项，以及旧 HTTPS 配对、错证拒绝、换票、解绑、Windows 身份重启和原路由权限回归。补充用例前的两次复跑各通过 86 项。
- `node --experimental-strip-types --test D:\harness\relay\worker.test.mjs` 通过 6 项。受限环境首轮启动子进程报 spawn EPERM，权限允许后同命令重跑通过。另以 Node 内存套接字和合成时钟调用 D:\harness\relay\worker.ts 的 Room，第 61 秒仍转发，第 121 秒丢弃过期扫码数据，原设备仍能转发。空快照撤销后旧帧无转发，旧设备票重入返回 403。
- 复用 D:\harness\src-tauri\target\relay-jvm 的已编译类和 Gradle 缓存，JUnitCore 独立运行 ConnectionAuthTest、TaskRouteTest 和 RelayLinkTest，17 项通过。
- 前轮另两项由执行方用上述路径的测试程序加 `mobile_access::relay::tests::local_ --ignored --nocapture --test-threads=1` 单跑，2 项通过，耗时 135.16 秒。审查核对执行方提供的输出和 D:\harness\src-tauri\src\mobile_access\relay_tests.rs 第 593–749 行，未重复启动 Wrangler。真实计时用同一桌面会话检查第 61 秒占槽、第 121 秒旧码失效且桌面在线。之后 JVM 通过专用管道接收内存测试证书和票，加载 Windows 调试 JNI 库，由桌面对码后完成激活、换票和只读 meta。第二轮注入手机保存失败，原设备保持不变。

未操作真机、部署公网、安装或发布。Android Keystore 和相机交互仅审阅代码，手机储存失败用合成回调验证。独立核查编译产物，未重跑四架构编译命令。审查为单独 GPT 会话，同模型复核，不构成跨模型独立批准。第 3 步难度建议 xhigh，执行和审查目标均为 max。实际执行模型与实际生效档位均为执行端未提供。

偏离事项无。

## agent 自己加的

无。
