# T284 手机远程连接第 1 步复审

## 提示词要求的

```json
{"verdict":"通过","reason":"修复后移动端相关测试 68 项全过。旧局域网路由及请求体限制保留，无监听时可完成鉴权、限流、幂等和认领。未发送回复的权限复核、容量预留及帧对象格式已补齐。通过范围限第 1 步。"}
```

2026-12-18，对照 D:\harness\t283-remote-connection-plan.md 第 79–98、157 行和 D:\harness\t283-remote-connection-plan-review.md 第三、六节，以 Git 29a767f84eb9924610d0815b93fe7bcc3e8d18dd 为基线，复核工作树中下列五个 Rust 文件。没有把工作树既有的 D:\harness\AGENTS.md 改动及其他报告列入实现。

### 初审问题与修复复核

初审时 67 个测试全部通过，但有三个边界缺少保证。执行方修复后，我重新检查源码并独立运行同一组测试，未见遗留阻断项。

| 初审发现 | 最终复核证据 |
|---|---|
| 已生成的回复只核对服务和连接代次，降权、撤销后仍可取出旧数据 | D:\harness\src-tauri\src\mobile_access\server.rs 第 768–785、927–957、1002–1011 行在准入时保存设备和权限，在取回复时复核身份、期限及权限。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 777–808、816–884 行确认原 200 回复在降权后被拒为 403，撤销、替换、过期后为 401，主动解绑仍返回 204 |
| 原先到生成回复时才判断发送容量，业务可能已受理 | D:\harness\src-tauri\src\mobile_access\server.rs 第 941–967、1012–1018 行在调用 Router 前按响应上限预留容量。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 680–742 行覆盖第 9 个在途请求、两个满页超过 1 MiB、释放后同序号重试、旧回复释放不影响新连接 |
| 仅依赖结构体反序列化无法保证元数据与嵌套字段采用具名对象 | D:\harness\src-tauri\src\mobile_protocol.rs 第 183–214、303–319、617–683 行要求顶层、params 和 headers 使用对象。拒绝位置数组和重复字段，固定 REQ、RES 向量按原字节往返 |

### 基线与业务路径

- **旧局域网入口**。D:\harness\src-tauri\src\mobile_access\mod.rs 第 136–159、197–249、279–306 行保留原身份恢复、端口监听和旧二维码条件。D:\harness\src-tauri\src\mobile_access\server.rs 第 696–725、1022 行起与基线比对，17 个路由模板、18 个方法与路径组合、请求体限制及 HTTPS 连接处理保持一致。原 HTTPS 回环测试和 Windows 身份恢复测试通过。
- **无监听闭环**。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 446–611、816–884 行用内存存储启用服务，断言没有监听句柄且不能生成旧二维码。一次票通过进程内原配对路由提交并批准，之后用 v2 帧换票、读 meta、条件读取、派发、重连查回执和解绑。重连清令牌及旧待批项，旧连接不能请求、取回复或再重连。
- **共享限频和代次**。D:\harness\src-tauri\src\mobile_access\server.rs 第 17–63、88–116、612–620、651–725、898–925 行每次启用建立一个 Router 和限频窗口，重连只更新连接状态。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 943–973 行验证跨重连第 7 次配对、第 91 次总请求均返回 429，Retry-After 为 60 秒。
- **原始字节和队列认领**。D:\harness\src-tauri\src\runner\mobile.rs 第 844–903、978–1069 行沿用原始请求体摘要，取得会话锁后按服务代次和当前设备权限认领。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 816–941、974–1038 行覆盖任务及刷新同键同内容复用回执、只改空格返回 409、重连后已受理任务仅可认领一次。降权、撤销、过期、替换和服务重启均阻止认领，旧服务请求失效。
- **协议及上限**。D:\harness\src-tauri\src\mobile_protocol.rs 第 4–130、553–683 行保留业务主版本 1，传输版本 2。外层头 22 字节，控制体最大 1 KiB，数据片段最大 16 KiB。内层元数据最多 4096 字节，正文最多 524288 字节，含前缀最大 528390 字节。向量检查错误版本、类型、截断、长度不符、超限及不允许的字段。D:\harness\src-tauri\src\mobile_access\server_tests.rs 第 613–742 行另验路由和头限制、写入版本不符、请求 2048 / 65536 / 16384 字节及响应 8192 / 524288 字节边界。

### 复核命令和限制

```powershell
cargo test --manifest-path 'D:\harness\src-tauri\Cargo.toml' --locked --no-default-features --lib mobile
```

修复后退出码 0，68 项通过，0 失败，0 忽略，193 项被过滤。Cargo 提示依赖 imap-proto v0.10.2 有未来兼容性警告。五个文件的 `git diff --check` 退出码 0，仅提示工作树换行符转换。审查测试前后五个文件 SHA-256 一致。

本次验证覆盖桌面 Rust 进程内适配和旧 HTTPS 回环。内存测试以合成身份、模拟保存与队列回调运行，调用实际认领逻辑，未启动模型任务。新通道未接公网中继、内层 TLS 或 Android 真机。分阶段配对、实际按序发送与断线查回执待后续步骤验证。尚未验证真机升级保留配对及旧手机识别新码。

审查难度建议 high，执行目标 xhigh，审查目标 max。实际执行模型与实际生效档位均为执行端未提供。执行与审查由不同 GPT 会话完成，未取得跨模型独立批准。审查方仅撰写本报告，未修改实现、暂存或提交。

## agent 自己加的

无。
