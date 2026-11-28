# Contributing to Relay Harness

感谢关注 Relay Harness（`relay-harness`）。欢迎通过 Issue 或 Pull Request 参与改进。

## 提交 Issue

- **Bug 反馈**：请附带操作系统版本、复现步骤、相关日志片段（请先移除邮箱、API Key、应用专用密码和本机隐私路径）以及期望行为。
- **功能建议**：请说明使用场景、最小改动思路以及对现有群聊/邮件闭环的影响。

## 提交 Pull Request

1. Fork 本仓库并从主分支拉出新分支。
2. 保持改动聚焦、最小化，不要在提交中包含个人配置（`harness.config.json`、`harness.state.json`、`.env`）、真实密钥或构建产物（`node_modules/`、`dist/`、`src-tauri/target/`）。
3. 提交前在本地跑通以下构建与测试命令：

```powershell
# 安装前端依赖
npm ci

# 前端 TypeScript 检查与打包
npm run build

# Rust 单元测试
cargo test --manifest-path src-tauri/Cargo.toml

# 编译 Windows 可执行文件（不生成安装包）
cargo tauri build --no-bundle
```

> 注：Rust 测试套件中带有 `#[ignore]` 标记的用例依赖本机真实 CLI 登录态、API Key 或本地历史状态，默认 `cargo test` 会自动跳过，无需在 CI/常规提交流程中强制运行。
