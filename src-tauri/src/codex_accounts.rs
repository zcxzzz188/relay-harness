use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Local, NaiveDateTime, NaiveTime, TimeZone, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

static POOL_LOCK: Mutex<()> = Mutex::new(());
const ALL_DISABLED: &str = "Codex 账号已全部禁用，请先解禁至少一个账号。";
// Empty names cannot be configured, so this owner identifies the default Codex environment.
pub const DEFAULT_ENVIRONMENT: &str = "";

pub(crate) fn account_disabled_error(name: &str) -> String {
    format!("Codex 账号 {name} 已禁用，请先解禁。")
}

pub fn continuation_notice(reason: &str) -> String {
    format!("本步骤从新会话续跑，原因：{reason}。工作区文件可能已改一半，先检查 git diff 和相关文件的现状，再接着完成本步骤；不要从头重做已经完成的部分。以下仍是本次任务原有的上下文与要求。")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    pub enabled: bool,
    pub exhausted_until: Option<i64>,
    // A local cooldown is not an official reset time.
    #[serde(default)]
    pub reset_unknown: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Pool {
    accounts: Vec<Account>,
    #[serde(default)]
    session_accounts: HashMap<String, String>,
}

impl Pool {
    fn all_disabled(&self) -> bool {
        !self.accounts.is_empty() && self.accounts.iter().all(|a| !a.enabled)
    }
}

#[derive(Serialize)]
pub struct AccountView {
    #[serde(flatten)]
    pub(crate) account: Account,
    directory: String,
    pub(crate) status: &'static str,
    login_command: String,
    logged_in: bool,
    pub(crate) official_usage: Option<crate::usage::Usage>,
}

#[derive(Serialize)]
pub struct PoolView {
    pub revision: String,
    pub accounts: Vec<AccountView>,
    pub available_count: usize,
    pub total_count: usize,
    pub next_session: Option<String>,
    pub gemini_usage: Option<crate::usage::Usage>,
}

#[derive(Clone, Copy)]
struct QuotaUsed {
    weekly: f64,
    five_hours: f64,
}

fn quota_used(usage: &crate::usage::Usage) -> Option<QuotaUsed> {
    if !usage.fresh() || usage.error.is_some() || usage.available != Some(true) {
        return None;
    }
    let used = |window: &str| {
        usage.windows.iter()
            .find(|w| w.group == "Codex" && w.window == window && !w.disabled)
            .and_then(|w| w.used_percent)
    };
    Some(QuotaUsed { weekly: used("weekly")?, five_hours: used("5h")? })
}

// Scan in manual order. Incomplete data keeps its place outside the two full tiers.
fn new_session_choice<'a>(
    available: impl Iterator<Item = (&'a Account, Option<QuotaUsed>)>,
) -> Option<(&'a Account, &'static str)> {
    let (account, quota) = available.reduce(|best, next| {
        let better = match (best.1, next.1) {
            (Some(a), Some(b)) => {
                // Less used means more remaining. A full week wins among full 5h windows.
                (b.five_hours != 0.0, b.weekly, b.five_hours)
                    < (a.five_hours != 0.0, a.weekly, a.five_hours)
            }
            (None, Some(b)) => b.five_hours == 0.0,
            (_, None) => false,
        };
        if better { next } else { best }
    })?;
    let reason = match quota {
        Some(q) if q.five_hours == 0.0 && q.weekly == 0.0 => "双满额优先",
        Some(q) if q.five_hours == 0.0 => "5 小时满额优先",
        Some(_) => "先比周额度，再比 5 小时额度",
        None => "手动优先级",
    };
    Some((account, reason))
}

pub(crate) fn preview(accounts: &[AccountView]) -> Option<(&Account, &'static str)> {
    new_session_choice(accounts.iter()
            .filter(|a| a.status == "available")
            .map(|a| (&a.account, a.official_usage.as_ref().and_then(quota_used))))
}

pub(crate) fn revision(accounts: &[AccountView]) -> String {
    use sha2::{Digest, Sha256};
    let values: Vec<_> = accounts.iter().map(|a| (&a.account.name, a.account.enabled, a.status)).collect();
    format!("{:x}", Sha256::digest(serde_json::to_vec(&values).unwrap()))
}

pub(crate) const CONFLICT: &str = "账号顺序或可用状态已变化，请刷新后重新确认";
impl From<Vec<AccountView>> for PoolView {
    fn from(accounts: Vec<AccountView>) -> Self {
        let next_session = preview(&accounts)
            .map(|(a, reason)| format!("{}（{}）", a.name, reason));
        Self {
            revision: revision(&accounts),
            next_session,
            available_count: accounts.iter().filter(|a| a.status == "available").count(),
            total_count: accounts.len(),
            accounts,
            gemini_usage: crate::usage::cached_gemini(),
        }
    }
}

#[derive(Serialize)]
pub struct ProbeResult {
    pub success: bool,
    pub detail: String,
}

#[cfg(windows)]
fn login_command(binary: &Path, home: &Path, name: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut command = std::process::Command::new("pwsh.exe");
    let script = format!(
        "$Host.UI.RawUI.WindowTitle = 'Harness Codex 登录 - {}'; & '{}' -c cli_auth_credentials_store=file login",
        name.replace('\'', "''"), binary.display().to_string().replace('\'', "''")
    );
    command
        .args(["-NoProfile", "-NoExit", "-Command", &script])
        .env("CODEX_HOME", home)
        .current_dir(home)
        .creation_flags(0x0000_0010); // CREATE_NEW_CONSOLE: login is explicitly user-interactive.
    command
}

fn device_prompt(value: &serde_json::Value) -> Option<(String, String)> {
    let result = value.get("result")?;
    if result["type"] != "chatgptDeviceCode"
        || result["verificationUrl"] != "https://auth.openai.com/codex/device" {
        return None;
    }
    let code = result["userCode"].as_str()?;
    if code.is_empty() || !code.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
        return None;
    }
    Some((result["loginId"].as_str()?.to_owned(), code.to_owned()))
}

fn probe_command(binary: &Path, home: &Path) -> tokio::process::Command {
    let mut command = if binary
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
    {
        let mut cmd = tokio::process::Command::new("cmd.exe");
        cmd.arg("/C").arg(binary);
        cmd
    } else {
        tokio::process::Command::new(binary)
    };
    command
        .args([
            "-c",
            "cli_auth_credentials_store=file",
            "exec",
            "--ignore-user-config",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--ephemeral",
            "--json",
            "Reply with OK only. Do not call tools or modify files.",
        ])
        .env("CODEX_HOME", home)
        .current_dir(home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

fn probe_result(success: bool, stdout: &str, stderr: &str) -> ProbeResult {
    let mut completed = false;
    let mut failed = false;
    let mut error = None;
    for line in stdout.lines() {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
            match value.get("type").and_then(|v| v.as_str()) {
                Some("turn.completed") => completed = true,
                Some("turn.failed") => failed = true,
                _ => {}
            }
            if matches!(
                value.get("type").and_then(|v| v.as_str()),
                Some("error" | "turn.failed")
            ) {
                if let Some(message) = value
                    .pointer("/error/message")
                    .or_else(|| value.get("message"))
                    .and_then(|v| v.as_str())
                {
                    error = Some(message.to_string());
                }
            }
        }
    }
    if success && completed && !failed {
        ProbeResult {
            success: true,
            detail: "验证成功：账号已完成最小模型请求".into(),
        }
    } else {
        let reason = error
            .or_else(|| (!stderr.trim().is_empty()).then(|| stderr.trim().to_string()))
            .unwrap_or_else(|| "Codex 未返回成功完成结果".into());
        ProbeResult {
            success: false,
            detail: format!("验证失败：{}", reason.chars().take(400).collect::<String>()),
        }
    }
}

async fn wait_for_probe(
    child: tokio::process::Child,
    timeout: std::time::Duration,
) -> Result<ProbeResult, String> {
    let pid = child.id();
    // Retain the child while terminating its process tree, rather than dropping it on timeout first.
    let mut output = Box::pin(child.wait_with_output());
    match tokio::time::timeout(timeout, &mut output).await {
        Ok(result) => {
            let output = result.map_err(|e| format!("读取验证结果失败：{e}"))?;
            Ok(probe_result(
                output.status.success(),
                &String::from_utf8_lossy(&output.stdout),
                &String::from_utf8_lossy(&output.stderr),
            ))
        }
        Err(_) => {
            #[cfg(windows)]
            if let Some(pid) = pid {
                let _ = tokio::process::Command::new("taskkill.exe")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .creation_flags(0x0800_0000)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .await;
            }
            #[cfg(not(windows))]
            let _ = pid;
            Err(format!(
                "验证超时（{} 秒），已结束探活进程；可稍后重试",
                timeout.as_secs()
            ))
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PoolAction {
    Add { name: String },
    Remove { name: String },
    Enable { name: String, enabled: bool },
    Move { name: String, delta: i32 },
    Restore { name: String },
    Sync { name: String },
}

#[derive(Clone)]
pub struct AccountStore {
    root: PathBuf,
}

pub struct QuotaError {
    pub raw_line: String,
    pub retry_at: i64,
    pub reset_at: Option<i64>,
    pub short_rate_limit: bool,
}

fn safe_name(name: &str) -> Result<(), String> {
    let reserved = [
        "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
        "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
    ];
    if name.is_empty()
        || name.chars().count() > 48
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        || reserved.contains(&name.to_ascii_lowercase().as_str())
    {
        return Err("账号名限 1–48 个字母、汉字、数字、- 或 _，不能使用 Windows 保留名".into());
    }
    Ok(())
}

fn io_error(e: impl std::fmt::Display) -> String {
    format!("Codex 账号池操作失败：{e}")
}

fn reject_link(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return Err(format!("账号目录拒绝链接或联接：{}", path.display()));
                }
            }
            if meta.file_type().is_symlink() {
                return Err(format!("账号目录拒绝符号链接：{}", path.display()));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(e)),
    }
}

fn main_codex_home() -> Result<PathBuf, String> {
    // Read the user's home only; never use the selected account's CODEX_HOME as the sync source.
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|home| PathBuf::from(home).join(".codex"))
        .ok_or_else(|| "无法定位用户主 Codex 配置目录".into())
}

pub(crate) fn is_main_codex_home(path: &Path) -> bool {
    let Ok(main) = main_codex_home() else {
        return false;
    };
    let normalize = |p: &Path| {
        fs::canonicalize(p)
            .or_else(|_| std::path::absolute(p))
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_lowercase()
    };
    let target = normalize(path);
    let protected = normalize(&main);
    target == protected || target.starts_with(&(protected + std::path::MAIN_SEPARATOR_STR))
}

fn has_auth(home: &Path) -> bool {
    let path = home.join("auth.json");
    if reject_link(&path).is_err() {
        return false;
    }
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let Ok(auth) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    ["access_token", "refresh_token"].iter().all(|key| {
        auth.get("tokens")
            .and_then(|t| t.get(key))
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    })
}

// Copy contents, never links: edits made by an account cannot flow back into the main home.
fn sync_tree(source: &Path, dest: &Path, ancestors: &mut HashSet<PathBuf>) -> Result<(), String> {
    reject_link(dest)?;
    if !source.exists() {
        if dest.is_dir() {
            remove_tree(dest)?;
        } else if dest.exists() {
            fs::remove_file(dest).map_err(io_error)?;
        }
        return Ok(());
    }
    let canonical = fs::canonicalize(source).map_err(io_error)?;
    if !ancestors.insert(canonical.clone()) {
        return Err("主 skills 目录存在循环链接，停止同步".into());
    }
    let result = (|| {
        if source.is_dir() {
            fs::create_dir_all(dest).map_err(io_error)?;
            for item in fs::read_dir(dest).map_err(io_error)? {
                let item = item.map_err(io_error)?;
                if !source.join(item.file_name()).exists() {
                    remove_tree(&item.path())?;
                }
            }
            for item in fs::read_dir(source).map_err(io_error)? {
                let item = item.map_err(io_error)?;
                sync_tree(&item.path(), &dest.join(item.file_name()), ancestors)?;
            }
        } else {
            if dest.exists() {
                fs::remove_file(dest).map_err(io_error)?;
            }
            fs::copy(source, dest).map_err(io_error)?;
        }
        Ok(())
    })();
    ancestors.remove(&canonical);
    result
}

fn remove_tree(path: &Path) -> Result<(), String> {
    reject_link(path)?;
    if path.is_dir() {
        for entry in fs::read_dir(path).map_err(io_error)? {
            remove_tree(&entry.map_err(io_error)?.path())?;
        }
        fs::remove_dir(path).map_err(io_error)
    } else {
        fs::remove_file(path).map_err(io_error)
    }
}

impl AccountStore {
    pub fn current() -> Self {
        Self {
            root: crate::config::resolve_data_dir().join("codex-accounts"),
        }
    }

    fn check_root(&self) -> Result<(), String> {
        if self
            .root
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return Err("账号池路径不能包含父目录跳转".into());
        }
        let absolute = std::path::absolute(&self.root).map_err(io_error)?;
        let protected = std::path::absolute(main_codex_home()?).map_err(io_error)?;
        for ancestor in absolute.ancestors() {
            reject_link(ancestor)?;
        }
        let mut anchor = absolute.as_path();
        let mut missing = Vec::new();
        while !anchor.exists() {
            missing.push(anchor.file_name().ok_or("无法解析账号池路径")?);
            anchor = anchor.parent().ok_or("无法解析账号池父目录")?;
        }
        let mut resolved = fs::canonicalize(anchor).map_err(io_error)?;
        for part in missing.into_iter().rev() {
            resolved.push(part);
        }
        if let Ok(main_resolved) = fs::canonicalize(&protected) {
            let root = resolved.to_string_lossy().to_lowercase();
            let main = main_resolved.to_string_lossy().to_lowercase();
            if root == main || root.starts_with(&(main + std::path::MAIN_SEPARATOR_STR)) {
                return Err("账号池不得写入用户主 ~/.codex 目录".into());
            }
        }
        let root_text = absolute.to_string_lossy().to_lowercase();
        let protected_text = protected.to_string_lossy().to_lowercase();
        if root_text == protected_text
            || root_text.starts_with(&(protected_text + std::path::MAIN_SEPARATOR_STR))
        {
            return Err("账号池不得写入用户主 ~/.codex 目录".into());
        }
        Ok(())
    }

    fn load(&self) -> Result<Pool, String> {
        self.check_root()?;
        let path = self.root.join("pool.json");
        reject_link(&path)?;
        match fs::read(path) {
            Ok(bytes) => {
                let pool: Pool = serde_json::from_slice(&bytes).map_err(io_error)?;
                let mut names = HashSet::new();
                for a in &pool.accounts {
                    safe_name(&a.name)?;
                    if !names.insert(a.name.to_lowercase()) {
                        return Err("账号池中存在重名账号".into());
                    }
                }
                Ok(pool)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Pool::default()),
            Err(e) => Err(io_error(e)),
        }
    }

    fn save(&self, pool: &Pool) -> Result<(), String> {
        self.check_root()?;
        fs::create_dir_all(&self.root).map_err(io_error)?;
        let path = self.root.join("pool.json");
        let pending = self.root.join("pool.json.tmp");
        reject_link(&path)?;
        reject_link(&pending)?;
        fs::write(&pending, serde_json::to_vec_pretty(pool).map_err(io_error)?)
            .map_err(io_error)?;
        fs::rename(pending, path).map_err(io_error)
    }

    pub fn home(&self, name: &str) -> Result<PathBuf, String> {
        safe_name(name)?;
        self.check_root()?;
        let home = self.root.join(name);
        reject_link(&home)?;
        Ok(home)
    }

    // Serialize admission and process creation with toggles, never the running process.
    pub(crate) fn with_enabled<T>(&self, name: &str, start: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let pool = self.load()?;
        let account = pool.accounts.iter().find(|a| a.name == name)
            .ok_or("账号不存在，请刷新列表后重试")?;
        if !account.enabled {
            return Err(if pool.all_disabled() { ALL_DISABLED.into() } else { account_disabled_error(name) });
        }
        start()
    }

    pub(crate) fn enabled(&self, name: &str) -> Result<bool, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        Ok(self.load()?.accounts.iter().any(|a| a.name == name && a.enabled))
    }

    fn configured_home(&self, name: &str) -> Result<PathBuf, String> {
        self.with_enabled(name, || Ok(()))?;
        let home = self.home(name)?;
        if !home.is_dir() {
            return Err("账号目录不存在，请先同步配置".into());
        }
        Ok(home)
    }

    pub(crate) async fn device_login(&self, name: &str) -> Result<String, String> {
        use std::process::Stdio;
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        const FAILED: &str = "未取得设备码，请确认账号允许设备码登录，或选择电脑登录";
        let home = self.configured_home(name)?;
        let binary = crate::agent::resolve_cli_binary(crate::models::AgentKind::Gpt)
            .ok_or("未找到 Codex CLI")?;
        let mut command = tokio::process::Command::new(binary);
        command.args(["-c", "cli_auth_credentials_store=file", "app-server"])
            .env("CODEX_HOME", &home).current_dir(&home).kill_on_drop(true)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = self.with_enabled(name, || command.spawn().map_err(|_| FAILED.to_string()))?;
        let mut input = child.stdin.take().ok_or(FAILED)?;
        let mut lines = BufReader::new(child.stdout.take().ok_or(FAILED)?).lines();
        let (login, code) = tokio::time::timeout(Duration::from_secs(30), async {
            input.write_all(b"{\"id\":1,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"harness_mobile\",\"version\":\"1\"}}}\n")
                .await.map_err(|_| FAILED)?;
            while let Some(line) = lines.next_line().await.map_err(|_| FAILED)? {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                match v["id"].as_u64() {
                    Some(1) if v.get("result").is_some() => {
                        self.with_enabled(name, || Ok(()))?;
                        input.write_all(b"{\"method\":\"initialized\"}\n{\"id\":2,\"method\":\"account/login/start\",\"params\":{\"type\":\"chatgptDeviceCode\"}}\n")
                            .await.map_err(|_| FAILED)?;
                    }
                    Some(2) => return device_prompt(&v).ok_or_else(|| FAILED.to_string()),
                    Some(1) => break,
                    _ => {}
                }
            }
            Err(FAILED.to_string())
        }).await.map_err(|_| "设备码请求超时")??;
        // Codex owns credential persistence. Only the prompt goes to the paired phone.
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(15 * 60), async {
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                    if v["method"] == "account/login/completed" && v["params"]["loginId"] == login {
                        break;
                    }
                }
            }).await;
            drop(input);
            let _ = child.kill().await;
        });
        Ok(code)
    }

    pub fn start_login(&self, name: &str) -> Result<(), String> {
        let home = self.configured_home(name)?;
        let binary = crate::agent::resolve_cli_binary(crate::models::AgentKind::Gpt)
            .ok_or("未找到 Codex CLI，请检查安装和 PATH")?;
        #[cfg(windows)]
        {
            self.with_enabled(name, || {
                login_command(&binary, &home, name).spawn()
                    .map(|_| ()).map_err(|e| format!("打开登录终端失败：{e}"))
            })
        }
        #[cfg(not(windows))]
        {
            let _ = (binary, home);
            Err("当前登录终端入口仅支持 Windows；请复制登录命令".into())
        }
    }

    pub async fn probe(&self, name: &str) -> Result<ProbeResult, String> {
        let home = self.configured_home(name)?;
        if !has_auth(&home) {
            return Err("账号未登录，请先完成登录".into());
        }
        let binary = crate::agent::resolve_cli_binary(crate::models::AgentKind::Gpt)
            .ok_or("未找到 Codex CLI，请检查安装和 PATH")?;
        let child = self.with_enabled(name, || {
            probe_command(&binary, &home).kill_on_drop(true).spawn()
                .map_err(|e| format!("启动验证失败：{e}"))
        })?;
        let result = wait_for_probe(child, std::time::Duration::from_secs(60)).await?;
        self.record_probe_result(name, &result)?;
        self.refresh_usage(true).await?;
        Ok(result)
    }

    fn record_probe_result(&self, name: &str, result: &ProbeResult) -> Result<(), String> {
        if result.success {
            self.configure(Some(PoolAction::Restore { name: name.into() }))?;
            crate::usage::invalidate(&self.home(name)?);
        }
        Ok(())
    }

    fn apply_usage(&self, observed: &Account, generation: u64, home: PathBuf, usage: crate::usage::Usage) -> Result<(), String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let mut pool = self.load()?;
        if let Some(account) = pool.accounts.iter_mut().find(|a| a.name == observed.name) {
            // A later execution error wins over a query that started before that error.
            if !account.enabled || account.exhausted_until != observed.exhausted_until || crate::usage::generation(&home) != generation { return Ok(()); }
            let old = (account.exhausted_until, account.reset_unknown);
            match usage.available {
                Some(true) => {
                    account.exhausted_until = None;
                    account.reset_unknown = false;
                }
                Some(false) => {
                    let now = Utc::now().timestamp();
                    let reset = usage.retry_at.filter(|&t| t > now)
                        .or_else(|| old.0.filter(|&t| !old.1 && t > now));
                    account.exhausted_until = reset.or(Some(now + 60));
                    account.reset_unknown = reset.is_none();
                }
                None => {}
            }
            if old != (account.exhausted_until, account.reset_unknown) { self.save(&pool)?; }
            crate::usage::put(home, usage);
        }
        Ok(())
    }

    pub async fn refresh_recovery_usage(&self, force: bool) -> Result<(), String> {
        self.refresh_usage(force).await
    }

    pub async fn refresh_usage(&self, force: bool) -> Result<(), String> {
        let _refresh = crate::usage::CODEX_REFRESH_LOCK.lock().await;
        let accounts = { let _lock = POOL_LOCK.lock().map_err(io_error)?; self.load()?.accounts };
        let mut queries = tokio::task::JoinSet::new();
        for account in accounts {
            if !account.enabled { continue; }
            let home = self.home(&account.name)?;
            if !has_auth(&home) { crate::usage::invalidate(&home); continue; }
            if !force && crate::usage::cached(&home).is_some_and(|u| u.fresh()) { continue; }
            let generation = crate::usage::generation(&home);
            let store = self.clone();
            queries.spawn(async move {
                let usage = crate::usage::query_codex(&store, &account.name, &home).await;
                (account, generation, home, usage)
            });
        }
        while let Some(result) = queries.join_next().await {
            let (observed, generation, home, usage) = result.map_err(io_error)?;
            self.apply_usage(&observed, generation, home, usage)?;
        }
        Ok(())
    }

    fn sync(&self, name: &str, source: &Path) -> Result<(), String> {
        let home = self.home(name)?;
        fs::create_dir_all(&home).map_err(io_error)?;
        for item in ["config.toml", "skills"] {
            sync_tree(&source.join(item), &home.join(item), &mut HashSet::new())?;
        }
        Ok(())
    }

    fn status(&self, a: &Account, now: i64) -> Result<&'static str, String> {
        if !a.enabled {
            return Ok("disabled");
        }
        if !has_auth(&self.home(&a.name)?) {
            return Ok("not_logged_in");
        }
        if let Some(available) = crate::usage::cached(&self.home(&a.name)?)
            .filter(|u| u.fresh()).and_then(|u| u.available) {
            return Ok(if available { "available" } else { "exhausted" });
        }
        if a.exhausted_until.is_some_and(|until| until > now) {
            return Ok("exhausted");
        }
        Ok("available")
    }

    pub fn configure(&self, action: Option<PoolAction>) -> Result<Vec<AccountView>, String> {
        self.configure_inner(move |_| Ok(action))
    }

    pub(crate) fn configure_checked(&self, expected: &str,
        action: impl FnOnce(&[AccountView]) -> Result<PoolAction, String>,
    ) -> Result<Vec<AccountView>, String> {
        self.configure_inner(|pool| {
            let rows = self.views(pool)?;
            if revision(&rows) != expected { return Err(CONFLICT.into()); }
            action(&rows).map(Some)
        })
    }

    fn configure_inner(&self, choose: impl FnOnce(&Pool) -> Result<Option<PoolAction>, String>) -> Result<Vec<AccountView>, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let mut pool = self.load()?;
        if let Some(action) = choose(&pool)? {
            match action {
                PoolAction::Add { name } => {
                    let name = name.trim().to_string();
                    safe_name(&name)?;
                    if pool
                        .accounts
                        .iter()
                        .any(|a| a.name.to_lowercase() == name.to_lowercase())
                    {
                        return Err("账号名称已存在".into());
                    }
                    self.sync(&name, &main_codex_home()?)?;
                    pool.accounts.push(Account {
                        name,
                        enabled: true,
                        exhausted_until: None, reset_unknown: false,
                    });
                }
                other => {
                    let name = match &other {
                        PoolAction::Remove { name }
                        | PoolAction::Enable { name, .. }
                        | PoolAction::Move { name, .. }
                        | PoolAction::Restore { name }
                        | PoolAction::Sync { name } => name,
                        PoolAction::Add { .. } => unreachable!(),
                    };
                    let i = pool
                        .accounts
                        .iter()
                        .position(|a| &a.name == name)
                        .ok_or("账号不存在")?;
                    match other {
                        PoolAction::Remove { .. } => {
                            pool.accounts.remove(i);
                        }
                        PoolAction::Enable { enabled, .. } => pool.accounts[i].enabled = enabled,
                        PoolAction::Restore { .. } => {
                            pool.accounts[i].exhausted_until = None;
                            pool.accounts[i].reset_unknown = false;
                        }
                        PoolAction::Move { delta, .. } => {
                            if delta != -1 && delta != 1 {
                                return Err("账号移动方向无效".into());
                            }
                            let target = i as i64 + delta as i64;
                            if target >= 0 && target < pool.accounts.len() as i64 {
                                pool.accounts.swap(i, target as usize);
                            }
                        }
                        PoolAction::Sync { .. } => {
                            self.sync(&pool.accounts[i].name, &main_codex_home()?)?
                        }
                        PoolAction::Add { .. } => unreachable!(),
                    }
                }
            }
            self.save(&pool)?;
        }
        self.views(&pool)
    }

    fn views(&self, pool: &Pool) -> Result<Vec<AccountView>, String> {
        let now = Utc::now().timestamp();
        pool.accounts
            .iter()
            .map(|a| {
                let directory = self.home(&a.name)?.display().to_string();
                // A child PowerShell scopes CODEX_HOME; the caller's shell environment is preserved.
                let script = format!(
                    "$env:CODEX_HOME = '{}'; codex -c cli_auth_credentials_store=file login",
                    directory.replace('\'', "''")
                );
                let login_command =
                    format!("pwsh -NoProfile -Command '{}'", script.replace('\'', "''"));
                Ok(AccountView {
                    account: a.clone(),
                    status: self.status(a, now)?,
                    logged_in: has_auth(&self.home(&a.name)?),
                    official_usage: crate::usage::cached(&self.home(&a.name)?),
                    directory,
                    login_command,
                })
            })
            .collect()
    }

    pub fn configured(&self) -> Result<bool, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        Ok(!self.load()?.accounts.is_empty())
    }

    /// Return `(pool_configured, candidate_homes)` for read-only live metadata queries
    /// (`model/list`), keeping pool priority order with available accounts first and
    /// never touching default `~/.codex`.
    pub(crate) fn model_query_homes(&self) -> Result<(bool, Vec<(String, PathBuf)>), String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let pool = self.load()?;
        let configured = !pool.accounts.is_empty();
        let now = Utc::now().timestamp();
        let mut available = Vec::new();
        let mut fallback = Vec::new();
        for a in &pool.accounts {
            if !a.enabled {
                continue;
            }
            let home = self.home(&a.name)?;
            if !has_auth(&home) {
                continue;
            }
            if self.status(a, now)? == "available" {
                available.push((a.name.clone(), home));
            } else {
                fallback.push((a.name.clone(), home));
            }
        }
        available.extend(fallback);
        Ok((configured, available))
    }

    pub fn next_account(&self, tried: &mut HashSet<String>) -> Result<Option<Account>, String> {
        self.select_account(tried, false, None)
    }

    pub fn select_account(
        &self, tried: &mut HashSet<String>, verified: bool, session: Option<&str>,
    ) -> Result<Option<Account>, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let pool = self.load()?;
        let owner = session.and_then(|id| pool.session_accounts.get(id));
        let now = Utc::now().timestamp();
        let mut candidates = Vec::new();
        for a in &pool.accounts {
            if tried.contains(&a.name) || self.status(a, now)? != "available" {
                continue;
            }
            let usage = crate::usage::cached(&self.home(&a.name)?);
            if verified && !usage.as_ref().is_some_and(|u| u.fresh() && u.available == Some(true)) {
                continue;
            }
            // Quota retries and switches keep the existing manual selection order.
            if verified || !tried.is_empty() || owner == Some(&a.name) {
                tried.insert(a.name.clone());
                return Ok(Some(a.clone()));
            }
            // If the owner is already unavailable, this is also a switch.
            candidates.push((a, if owner.is_none() { usage.as_ref().and_then(quota_used) } else { None }));
        }
        Ok(new_session_choice(candidates.into_iter()).map(|(account, _)| {
            tried.insert(account.name.clone());
            account.clone()
        }))
    }

    pub fn resume_for(
        &self,
        session: Option<&str>,
        account: &str,
    ) -> Result<Option<String>, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let pool = self.load()?;
        Ok(session
            .filter(|sid| {
                pool.session_accounts
                    .get(*sid)
                    .map(|name| name == account)
                    .unwrap_or(account == DEFAULT_ENVIRONMENT)
            })
            .map(str::to_owned))
    }

    pub fn remember_session(&self, session: String, account: String) -> Result<(), String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let mut pool = self.load()?;
        if pool
            .session_accounts
            .get(&session)
            .is_some_and(|owner| owner != &account)
        {
            return Err(format!("Codex 会话 {session} 已属于另一账号，拒绝改写归属"));
        }
        pool.session_accounts.insert(session, account);
        self.save(&pool)
    }

    pub fn session_owner(&self, session: &str) -> Result<Option<String>, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        Ok(self.load()?.session_accounts.get(session).cloned())
    }

    pub fn forget_session(&self, session: &str) -> Result<(), String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let mut pool = self.load()?;
        if pool.session_accounts.remove(session).is_some() {
            self.save(&pool)?;
        }
        Ok(())
    }

    pub fn mark_exhausted(&self, name: &str, until: i64) -> Result<(), String> {
        self.record_exhaustion(name, until, false)
    }

    pub fn record_exhaustion(&self, name: &str, until: i64, unknown: bool) -> Result<(), String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let mut pool = self.load()?;
        let account = pool
            .accounts
            .iter_mut()
            .find(|a| a.name == name)
            .ok_or("执行中的账号已移出账号池，停止切换")?;
        account.exhausted_until = Some(until);
        account.reset_unknown = unknown;
        crate::usage::invalidate(&self.home(name)?);
        self.save(&pool)
    }

    // Automatic recovery requires a positive account/rateLimits/read result. An expired
    // cooldown or a failed metadata query never launches a paid turn on its own.
    pub fn quota_availability(&self, verified: bool) -> Result<crate::quota::Availability, String> {
        use crate::quota::Availability;
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let now = Utc::now().timestamp();
        let mut first = None;
        let mut reset_at: Option<i64> = None;
        let mut unknown = false;
        for a in self.load()?.accounts {
            let state = self.status(&a, now)?;
            if matches!(state, "disabled" | "not_logged_in") { continue; }
            let usage = crate::usage::cached(&self.home(&a.name)?).filter(|u| u.fresh());
            if state == "available" && (!verified || usage.as_ref().is_some_and(|u| u.available == Some(true))) {
                return Ok(Availability::Ready);
            }
            first.get_or_insert(a.name);
            if let Some(t) = a.exhausted_until.filter(|&t| !a.reset_unknown && t > now) {
                reset_at = Some(reset_at.map_or(t, |prior| prior.min(t)));
            } else {
                unknown = true;
            }
        }
        Ok(match first {
            Some(account) => Availability::Waiting { account, reset_at, unknown },
            None => Availability::Unavailable,
        })
    }

    pub fn unavailable_report(&self) -> Result<String, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let pool = self.load()?;
        if pool.all_disabled() {
            return Ok(ALL_DISABLED.into());
        }
        let mut lines =
            vec!["Codex 账号池无可用账号，本步骤已停止（本步已尝试的账号不再重试）：".into()];
        for a in pool.accounts {
            let state = self.status(&a, Utc::now().timestamp())?;
            let state = match state {
                "disabled" => "已禁用",
                "not_logged_in" => "未登录",
                "exhausted" => "额度耗尽",
                _ => "冷却已结束，本步已尝试",
            };
            lines.push(format!(
                "{}：{}；预计恢复 {}",
                a.name,
                state,
                a.exhausted_until
                    .filter(|_| !a.reset_unknown)
                    .and_then(|t| DateTime::from_timestamp(t, 0))
                    .map(|t| t
                        .with_timezone(&Local)
                        .format("%Y-%m-%d %H:%M:%S %:z")
                        .to_string())
                    .unwrap_or_else(|| if state == "额度耗尽" { "未知".into() } else { "无（需启用或登录）".into() })
            ));
        }
        Ok(lines.join("\n"))
    }
}

pub fn classify_quota_error(error: &str, now: i64) -> Option<QuotaError> {
    let mut short = None;
    for line in error.lines() {
        let lower = line
            .replace('’', "'")
            .replace("\\u2019", "'")
            .to_ascii_lowercase();
        if lower.contains("mcp")
            || lower.contains("disk quota")
            || lower.contains("storage quota")
            || lower.contains("filesystem")
        {
            continue;
        }
        let usage = [
            "you've hit your usage limit",
            "you have hit your usage limit",
            "you have reached your usage limit",
            "usage limit reached",
            "usage limit exceeded",
            "usage limit has been reached",
            "usage_limit_reached",
            "usagelimitexceeded",
            "usage_limit_exceeded",
            "insufficient_quota",
            "you exceeded your current quota",
            "individual quota reached",
            "model quota reached",
            "quota reached",
            "quota exhausted",
            "quota_exhausted",
            "quota exceeded",
            "resource_exhausted",
            "resource exhausted",
            "weekly limit reached",
            "weekly limit exceeded",
            "five hour limit reached",
            "5-hour limit reached",
            "5 hour limit reached",
            "额度耗尽",
            "配额耗尽",
        ]
        .iter()
        .any(|s| lower.contains(s));
        let rate = [
            "rate limit reached",
            "rate limit exceeded",
            "rate_limit_exceeded",
            "too many requests",
        ]
        .iter()
        .any(|s| lower.contains(s));
        if !usage && !rate {
            continue;
        }
        let reset_at = parse_reset_time(line, now).or_else(|| parse_reset_time(error, now));
        let quota = QuotaError {
            raw_line: line.to_string(), reset_at,
            retry_at: reset_at.unwrap_or(now + 60),
            short_rate_limit: !usage,
        };
        if usage { return Some(quota); }
        short.get_or_insert(quota);
    }
    short
}

fn parse_reset_time(line: &str, now: i64) -> Option<i64> {
    let seconds = Regex::new(r#"(?i)(?:resets?_?in_?seconds|retry_?after_?seconds)[\s"':=]+(\d{1,9})"#).unwrap();
    if let Some(c) = seconds.captures(line) {
        let delay = c[1].parse::<i64>().ok()?;
        if delay > 0 { return Some(now.saturating_add(delay)); }
    }
    let epoch = Regex::new(r#"(?i)(?:resets?_?at|reset_timestamp)[\s"':=]+(\d{10,13})"#).unwrap();
    if let Some(c) = epoch.captures(line) {
        let mut t: i64 = c[1].parse().ok()?;
        if t > 10_000_000_000 {
            t /= 1000;
        }
        if t > now {
            return Some(t);
        }
    }
    let iso = Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:Z|[+-]\d{2}:\d{2})").unwrap();
    for m in iso.find_iter(line) {
        if let Ok(t) = DateTime::parse_from_rfc3339(m.as_str()) {
            if t.timestamp() > now {
                return Some(t.timestamp());
            }
        }
    }
    let relative = Regex::new(r#"(?i)(?:try again|retry|resets?) in ([^".;\r\n]+)"#).unwrap();
    if let Some(c) = relative.captures(line) {
        let units = Regex::new(r"(?i)(\d{1,6})\s*([a-z]+)").unwrap();
        let seconds: i64 = units
            .captures_iter(&c[1])
            .map(|m| {
                let mult = match m[2].to_ascii_lowercase().as_str() {
                    "d" | "day" | "days" => 86_400,
                    "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
                    "m" | "min" | "mins" | "minute" | "minutes" => 60,
                    "s" | "sec" | "secs" | "second" | "seconds" => 1,
                    _ => 0,
                };
                m[1].parse::<i64>().unwrap_or(0).saturating_mul(mult)
            })
            .sum();
        if seconds > 0 {
            return Some(now.saturating_add(seconds));
        }
    }
    let dated = Regex::new(r"(?i)(?:try again|resets?) at ([a-z]+) (\d{1,2})(?:st|nd|rd|th)?,? (\d{4}) (\d{1,2}:\d{2}(?:\s*[ap]m)?)").unwrap();
    if let Some(c) = dated.captures(line) {
        let text = format!(
            "{} {} {} {}",
            &c[1],
            &c[2],
            &c[3],
            c[4].to_ascii_uppercase()
        );
        for format in [
            "%b %d %Y %I:%M %p",
            "%B %d %Y %I:%M %p",
            "%b %d %Y %H:%M",
            "%B %d %Y %H:%M",
        ] {
            if let Ok(date) = NaiveDateTime::parse_from_str(&text, format) {
                if let Some(reset) = Local.from_local_datetime(&date).single() {
                    if reset.timestamp() > now {
                        return Some(reset.timestamp());
                    }
                }
            }
        }
    }
    let time =
        Regex::new(r"(?i)(?:try again|resets?) at ([0-9]{1,2}:[0-9]{2}(?:\s*[AP]M)?)").unwrap();
    if let Some(c) = time.captures(line) {
        let time = NaiveTime::parse_from_str(&c[1].to_ascii_uppercase(), "%I:%M %p")
            .or_else(|_| NaiveTime::parse_from_str(&c[1], "%H:%M"))
            .ok()?;
        let local_now = Local.timestamp_opt(now, 0).single()?;
        let mut day = local_now.date_naive();
        if time <= local_now.time() {
            day = day.succ_opt()?;
        }
        return Local
            .from_local_datetime(&NaiveDateTime::new(day, time))
            .single()
            .map(|t| t.timestamp());
    }
    None
}

pub fn classify_session_invalid_error(error: &str) -> Option<String> {
    let missing = Regex::new(r#"(?i)\b(?:thread|session)(?:[ _]id)?\s*[:=]?\s*(?:["']?[-a-z0-9_]+["']?\s+)?(?:not found|does not exist)\b|\bunknown (?:thread|session) id\b|\bno rollout found\b"#).unwrap();
    error
        .lines()
        .find(|line| {
            let lower = line.to_ascii_lowercase();
            !lower.contains("mcp")
                && (missing.is_match(line)
                    || [
                        "threadnotfound",
                        "sessionnotfound",
                        "thread_not_found",
                        "session_not_found",
                    ]
                    .iter()
                    .any(|s| lower.contains(s)))
        })
        .map(str::to_owned)
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn mobile_login_returns_only_the_official_device_prompt() {
        let mut reply = serde_json::json!({"result":{"type":"chatgptDeviceCode","loginId":"id",
            "verificationUrl":"https://auth.openai.com/codex/device","userCode":"ABCD-1234","extra":"private"}});
        assert_eq!(super::device_prompt(&reply), Some(("id".into(), "ABCD-1234".into())));
        reply["result"]["verificationUrl"] = serde_json::json!("https://example.invalid/");
        assert!(super::device_prompt(&reply).is_none());
    }

    use super::*;

    pub(crate) struct Fixture(pub(crate) AccountStore);

    impl Fixture {
        pub(crate) fn new() -> Self {
            // Several parallel mobile tests can observe the same Windows clock tick.
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "harness-codex-pool ' fixture-{}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&root).unwrap();
            Self(AccountStore { root })
        }

        pub(crate) fn roles(&self) -> PathBuf {
            let path = self.0.root.join("roles.json");
            fs::write(&path, include_bytes!("../../agent-roles.json")).unwrap();
            path
        }

        pub(crate) fn usage(&self, name: &str, used_5h: f64, used_week: f64) {
            let usage = crate::usage::parse_codex(&serde_json::json!({
                "rateLimits": {
                    "primary": {"windowDurationMins": 300, "usedPercent": used_5h},
                    "secondary": {"windowDurationMins": 10080, "usedPercent": used_week}
                }
            })).unwrap();
            crate::usage::put(self.0.home(name).unwrap(), usage);
        }

        pub(crate) fn accounts(&self, names: &[&str]) {
            let mut pool = Pool::default();
            for name in names {
                pool.accounts.push(Account {
                    name: name.to_string(),
                    enabled: true,
                    exhausted_until: None, reset_unknown: false,
                });
                let home = self.0.home(name).unwrap();
                fs::create_dir_all(&home).unwrap();
                fs::write(home.join("auth.json"), r#"{"tokens":{"access_token":"fixture-access","refresh_token":"fixture-refresh"}}"#).unwrap();
            }
            self.0.save(&pool).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            assert!(self.0.root.starts_with(std::env::temp_dir()));
            remove_tree(&self.0.root).unwrap();
        }
    }

    #[test]
    fn disable_and_reenable_survive_reload_and_preserve_auth_and_owner() {
        let f = Fixture::new();
        f.accounts(&["full", "partial", "other"]);
        f.usage("full", 0.0, 0.0);
        f.usage("partial", 21.0, 32.0);
        f.usage("other", 0.0, 40.0);
        f.0.remember_session("thread".into(), "full".into()).unwrap();
        let auth = f.0.home("full").unwrap().join("auth.json");
        let original = fs::read(&auth).unwrap();
        let toggle = |store: &AccountStore, enabled| {
            let rev = revision(&store.configure(None).unwrap());
            store.configure_checked(&rev, |_| Ok(PoolAction::Enable {
                name: "full".into(), enabled,
            })).unwrap();
        };
        toggle(&f.0, false);
        let restarted = AccountStore { root: f.0.root.clone() };
        let view = PoolView::from(restarted.configure(None).unwrap());
        assert_eq!(view.accounts[0].status, "disabled");
        assert!(view.accounts[0].logged_in);
        assert_eq!(fs::read(&auth).unwrap(), original);
        assert_eq!(view.next_session.as_deref(), Some("other（5 小时满额优先）"));
        assert_eq!(restarted.next_account(&mut HashSet::new()).unwrap().unwrap().name, "other");
        for verified in [false, true] {
            let selected = restarted.select_account(&mut HashSet::new(), verified, Some("thread")).unwrap().unwrap();
            assert_eq!(selected.name, "partial");
            assert!(restarted.resume_for(Some("thread"), &selected.name).unwrap().is_none());
        }
        toggle(&restarted, true);
        let view = PoolView::from(f.0.configure(None).unwrap());
        assert_eq!(view.accounts[0].status, "available");
        assert!(view.accounts[0].logged_in);
        assert_eq!(fs::read(&auth).unwrap(), original);
        assert_eq!(view.next_session.as_deref(), Some("full（双满额优先）"));
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "full");
        assert_eq!(f.0.resume_for(Some("thread"), "full").unwrap().as_deref(), Some("thread"));
    }

    #[tokio::test]
    async fn disabled_account_blocks_probe_and_usage_even_with_valid_auth() {
        let f = Fixture::new();
        f.accounts(&["a"]);
        let observed = f.0.load().unwrap().accounts.remove(0);
        let home = f.0.home("a").unwrap();
        let generation = crate::usage::generation(&home);
        f.0.configure(Some(PoolAction::Enable { name: "a".into(), enabled: false })).unwrap();
        assert_eq!(f.0.probe("a").await.err().as_deref(), Some(ALL_DISABLED));
        assert_eq!(f.0.start_login("a").unwrap_err(), ALL_DISABLED);
        f.0.refresh_usage(true).await.unwrap();
        f.0.refresh_recovery_usage(true).await.unwrap();
        let late = crate::usage::parse_codex(&serde_json::json!({
            "ordinaryUsageAllowed":false, "rateLimits":{}
        })).unwrap();
        f.0.apply_usage(&observed, generation, home.clone(), late).unwrap();
        assert!(crate::usage::cached(&home).is_none());
        assert!(f.0.load().unwrap().accounts[0].exhausted_until.is_none());
        assert!(has_auth(&home));
    }

    #[test]
    fn new_session_prefers_full_quota_over_manual_order_and_local_cooldown() {
        let f = Fixture::new();
        f.accounts(&["a", "b", "c"]);
        f.0.mark_exhausted("c", Utc::now().timestamp() + 3600).unwrap();
        f.usage("a", 13.0, 13.0);
        f.usage("b", 0.0, 43.0);
        f.usage("c", 0.0, 0.0);
        let mut tried = HashSet::new();
        assert_eq!(f.0.next_account(&mut tried).unwrap().unwrap().name, "c");
        assert_eq!(tried, HashSet::from(["c".to_owned()]));
        let view = PoolView::from(f.0.configure(None).unwrap());
        assert_eq!(view.next_session.as_deref(), Some("c（双满额优先）"));
    }

    #[test]
    fn full_quota_ties_follow_manual_order() {
        let f = Fixture::new();
        f.accounts(&["a", "b", "c"]);
        f.usage("b", 0.0, 0.0);
        f.usage("c", 0.0, 0.0);
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "b");
        f.0.configure(Some(PoolAction::Move { name: "c".into(), delta: -1 })).unwrap();
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "c");
    }

    #[test]
    fn five_hour_full_prefers_more_weekly_then_manual_order() {
        let f = Fixture::new();
        f.accounts(&["a", "b", "c", "d"]);
        f.usage("a", 0.01, 0.0);
        f.usage("b", 0.0, 80.0);
        f.usage("c", 0.0, 20.0);
        f.usage("d", 0.0, 20.0);
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "c");
        let view = PoolView::from(f.0.configure(None).unwrap());
        assert_eq!(view.next_session.as_deref(), Some("c（5 小时满额优先）"));
    }

    #[test]
    fn ordinary_quota_prefers_weekly_then_five_hours_then_manual_order() {
        let f = Fixture::new();
        f.accounts(&["a", "b", "c", "d", "e"]);
        f.usage("a", 100.0, 0.0);
        f.usage("b", 1.0, 20.01);
        f.usage("c", 80.0, 20.0);
        f.usage("d", 70.0, 20.0);
        f.usage("e", 70.0, 20.0);
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "d");
        let view = PoolView::from(f.0.configure(None).unwrap());
        assert_eq!(view.next_session.as_deref(), Some("d（先比周额度，再比 5 小时额度）"));
    }

    #[test]
    fn missing_stale_or_failed_usage_keeps_manual_fallback_without_full_priority() {
        let f = Fixture::new();
        f.accounts(&["a", "b", "c", "d", "e", "f"]);
        f.usage("b", 5.0, 0.01);
        f.usage("c", 1.0, 0.0);
        for name in ["d", "e", "f"] {
            f.usage(name, 0.0, 0.0);
            let home = f.0.home(name).unwrap();
            let mut usage = crate::usage::cached(&home).unwrap();
            match name {
                "d" => usage.windows.truncate(1),
                "e" => usage.checked_at -= 120,
                _ => usage.error = Some("查询失败".into()),
            }
            assert!(quota_used(&usage).is_none());
            crate::usage::put(home, usage);
        }
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "a");
        let view = PoolView::from(f.0.configure(None).unwrap());
        assert_eq!(view.next_session.as_deref(), Some("a（手动优先级）"));
        f.usage("b", 0.0, 0.01);
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "b");
    }

    #[test]
    fn quota_switch_and_verified_recovery_keep_manual_order() {
        let f = Fixture::new();
        f.accounts(&["a", "b", "c"]);
        f.usage("a", 13.0, 13.0);
        f.usage("b", 0.0, 0.0);
        f.usage("c", 0.0, 0.0);
        f.0.remember_session("existing".into(), "a".into()).unwrap();
        assert_eq!(f.0.select_account(&mut HashSet::new(), false, Some("existing")).unwrap().unwrap().name, "a");
        let mut tried = HashSet::new();
        assert_eq!(f.0.next_account(&mut tried).unwrap().unwrap().name, "b");
        f.0.mark_exhausted("b", Utc::now().timestamp() + 3600).unwrap();
        assert_eq!(f.0.next_account(&mut tried).unwrap().unwrap().name, "a");
        assert_eq!(f.0.select_account(&mut HashSet::new(), true, None).unwrap().unwrap().name, "a");
    }

    #[test]
    fn official_usage_overrides_cooldown_and_probe_recovers_selection() {
        let f = Fixture::new();
        f.accounts(&["a", "b"]);
        f.0.mark_exhausted("a", Utc::now().timestamp() + 86400).unwrap();
        let observed = f.0.load().unwrap().accounts[0].clone();
        let available = crate::usage::parse_codex(&serde_json::json!({"ordinaryUsageAllowed":true,"rateLimits":{}})).unwrap();
        let home = f.0.home("a").unwrap();
        f.0.apply_usage(&observed, crate::usage::generation(&home), home.clone(), available.clone()).unwrap();
        assert_eq!(f.0.load().unwrap().accounts[0].exhausted_until, None);
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "a");

        let before_error = f.0.load().unwrap().accounts[0].clone();
        let before_generation = crate::usage::generation(&home);
        f.0.mark_exhausted("a", Utc::now().timestamp() + 3600).unwrap();
        f.0.apply_usage(&before_error, before_generation, home.clone(), available.clone()).unwrap();
        assert!(crate::usage::cached(&home).is_none());
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "b");

        let same_deadline = f.0.load().unwrap().accounts[0].clone();
        let generation = crate::usage::generation(&home);
        f.0.mark_exhausted("a", same_deadline.exhausted_until.unwrap()).unwrap();
        f.0.apply_usage(&same_deadline, generation, home.clone(), available).unwrap();
        assert!(crate::usage::cached(&home).is_none(), "新额度错误即使重置时间相同也不能被旧查询覆盖");

        f.0.record_probe_result("a", &ProbeResult { success: false, detail: "网络失败".into() }).unwrap();
        assert!(f.0.load().unwrap().accounts[0].exhausted_until.is_some());
        f.0.record_probe_result("a", &ProbeResult { success: true, detail: "OK".into() }).unwrap();
        assert_eq!(f.0.load().unwrap().accounts[0].exhausted_until, None);
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "a");

        let observed = f.0.load().unwrap().accounts[0].clone();
        let until = Utc::now().timestamp() + 7200;
        let exhausted = crate::usage::parse_codex(&serde_json::json!({"ordinaryUsageAllowed":false,"rateLimits":{"primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":until}}})).unwrap();
        f.0.apply_usage(&observed, crate::usage::generation(&home), home.clone(), exhausted).unwrap();
        assert_eq!(f.0.load().unwrap().accounts[0].exhausted_until, Some(until));
        let observed = f.0.load().unwrap().accounts[0].clone();
        let unknown = crate::usage::parse_codex(&serde_json::json!({"rateLimits":{}})).unwrap();
        f.0.apply_usage(&observed, crate::usage::generation(&home), home, unknown).unwrap();
        assert_eq!(f.0.next_account(&mut HashSet::new()).unwrap().unwrap().name, "b");
    }

    #[tokio::test]
    #[ignore = "queries official usage for the configured accounts and reconciles cooldowns"]
    async fn refresh_official_usage_live() {
        assert!(std::env::var("HARNESS_CONFIG_DIR").is_ok(), "请显式指定已安装应用的数据目录");
        let store = AccountStore::current();
        assert!(store.configure(None).unwrap().iter().any(|a| a.account.enabled && a.logged_in), "需要已启用且已登录的账号");
        store.refresh_usage(true).await.unwrap();
        for account in store.configure(None).unwrap() {
            if !account.account.enabled || !account.logged_in { continue; }
            let u = account.official_usage.as_ref().unwrap();
            println!("{}: status={}, usage={}", account.account.name, account.status, serde_json::to_string(u).unwrap());
            assert!(u.error.is_none(), "{} 官方用量查询失败", account.account.name);
        }
        let gemini = crate::usage::refresh_gemini(true).await;
        println!("Antigravity: {}", serde_json::to_string(&gemini).unwrap());
        assert!(gemini.error.is_none());
    }

    #[test]
    fn quota_classification_is_conservative_and_cooldowns_are_bounded() {
        let now = 1_800_000_000;
        for line in [
            "You've hit your usage limit",
            "usage limit reached",
            "usage_limit_reached",
            "usageLimitExceeded",
            "insufficient_quota",
            "You exceeded your current quota",
        ] {
            let q = classify_quota_error(line, now).unwrap();
            assert_eq!(q.raw_line, line);
            assert_eq!(q.retry_at, now + 60);
            assert!(!q.short_rate_limit);
        }
        for line in [
            "rate limit reached",
            "rate_limit_exceeded",
            "Too many requests",
        ] {
            let q = classify_quota_error(line, now).unwrap();
            assert_eq!(q.retry_at, now + 60);
            assert!(q.short_rate_limit);
        }
        for line in [
            "connection reset",
            "HTTP 503",
            "invalid model",
            "unknown argument --usage",
            "usage limit is not reached",
            "disk quota exceeded",
            "MCP server error: usage limit reached",
            "contextWindowExceeded",
            "unauthorized",
            "429",
            "rate limit configuration invalid",
        ] {
            assert!(classify_quota_error(line, now).is_none(), "{line}");
        }
        assert_eq!(
            classify_quota_error("usage limit reached; resets_at=1800000123", now)
                .unwrap()
                .retry_at,
            now + 123
        );
        assert_eq!(
            classify_quota_error("usage limit reached; try again in 2h 3m 4s", now)
                .unwrap()
                .retry_at,
            now + 7384
        );
        assert_eq!(
            classify_quota_error("rate limit reached; retry in 30 seconds", now)
                .unwrap()
                .retry_at,
            now + 30
        );
        let reset = Utc.timestamp_opt(now + 100, 0).unwrap().to_rfc3339();
        assert_eq!(
            classify_quota_error(&format!("usage limit reached; resets_at={reset}"), now)
                .unwrap()
                .retry_at,
            now + 100
        );
        let reset = Local
            .timestamp_opt(now + 3600, 0)
            .unwrap()
            .format("%H:%M")
            .to_string();
        let q = classify_quota_error(&format!("usage limit reached; try again at {reset}"), now)
            .unwrap();
        assert!(q.retry_at > now && q.retry_at <= now + 3600);
    }

    #[test]
    fn gemini_quota_errors_and_compact_reset_durations_are_parsed_accurately() {
        let now = 1_800_000_000;
        let real_agy = concat!(
            "error: Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h35m37s.\n",
            r#"AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3h35m37s.","status":"RESOURCE_EXHAUSTED","error_code":429,"code_kind":"http","retryable":true}"#,
        );
        let q = classify_quota_error(real_agy, now).unwrap();
        assert!(!q.short_rate_limit);
        assert_eq!(q.reset_at, Some(now + 3 * 3600 + 35 * 60 + 37));
        assert_eq!(q.retry_at, now + 3 * 3600 + 35 * 60 + 37);

        let days = classify_quota_error(
            "RESOURCE_EXHAUSTED: You have reached your weekly limit. Resets in 6 days, 23 hours.",
            now,
        )
        .unwrap();
        assert_eq!(days.reset_at, Some(now + 6 * 86_400 + 23 * 3600));

        let compact_days = classify_quota_error(
            "Quota exhausted. Resets in 1d2h3m4s. (response may be truncated)",
            now,
        )
        .unwrap();
        assert_eq!(compact_days.reset_at, Some(now + 86_400 + 2 * 3600 + 3 * 60 + 4));

        let unknown_unit = classify_quota_error("RESOURCE_EXHAUSTED: resets in 1 month", now).unwrap();
        assert_eq!(unknown_unit.reset_at, None);
        assert_eq!(unknown_unit.retry_at, now + 60);

        for negative in [
            "disk quota exceeded",
            "storage quota reached",
            "MCP server error: RESOURCE_EXHAUSTED",
        ] {
            assert!(classify_quota_error(negative, now).is_none(), "{negative}");
        }
    }

    #[test]
    fn quota_precedes_transient_errors_and_keeps_unknown_deadlines_separate() {
        let now = 1_800_000_000;
        let q = classify_quota_error("rate limit exceeded\nthread not found\nYou’ve hit your usage limit", now).unwrap();
        assert!(!q.short_rate_limit);
        assert_eq!(q.reset_at, None);
        assert_eq!(classify_quota_error("usage_limit_reached resets_at=1800000042", now).unwrap().reset_at, Some(now + 42));
        assert_eq!(classify_quota_error(r#"{"code":"usage_limit_reached","resets_in_seconds":64}"#, now).unwrap().reset_at, Some(now + 64));
        let f = Fixture::new();
        f.accounts(&["a","b"]);
        let deadline = Utc::now().timestamp() + 600;
        f.0.record_exhaustion("a", deadline, true).unwrap();
        f.0.mark_exhausted("b", deadline).unwrap();
        assert_eq!(f.0.quota_availability(false).unwrap(), crate::quota::Availability::Waiting {
            account: "a".into(), reset_at: Some(deadline), unknown: true
        });
        f.0.mark_exhausted("a", 1).unwrap();
        assert_ne!(f.0.quota_availability(true).unwrap(), crate::quota::Availability::Ready);
        assert!(f.0.select_account(&mut HashSet::new(), true, None).unwrap().is_none());
    }

    #[test]
    fn quota_clock_only_reset_uses_the_next_local_occurrence() {
        let now = Local.with_ymd_and_hms(2026, 12, 12, 17, 10, 0).unwrap().timestamp();
        let expected = Local.with_ymd_and_hms(2026, 12, 12, 22, 10, 0).unwrap().timestamp();
        let message = r#"{"type":"error","message":"You’ve hit your usage limit. Try again at 10:10 PM."}"#;
        assert_eq!(classify_quota_error(message, now).unwrap().reset_at, Some(expected));
        let tomorrow = Local.with_ymd_and_hms(2026, 12, 13, 22, 10, 0).unwrap().timestamp();
        assert_eq!(classify_quota_error(message, expected + 1).unwrap().reset_at, Some(tomorrow));
    }

    #[test]
    fn t160_smart_apostrophe_quota_preserves_full_reset_date() {
        let now = Local
            .with_ymd_and_hms(2026, 12, 11, 12, 45, 32)
            .single()
            .unwrap()
            .timestamp();
        let error =
            "You’ve hit your usage limit. Upgrade to Pro or try again at Dec 13th, 2026 7:14 PM.";
        let quota = classify_quota_error(error, now).expect("T160 quota must be classified");
        let reset = Local
            .with_ymd_and_hms(2026, 12, 13, 19, 14, 0)
            .single()
            .unwrap()
            .timestamp();
        assert_eq!(quota.retry_at, reset);
        assert_eq!(quota.raw_line, error);
        let json_error = format!(
            "{{\"type\":\"turn.failed\",\"error\":{{\"message\":\"{}\"}}}}",
            error.replace('’', "\\u2019")
        );
        assert_eq!(
            classify_quota_error(&json_error, now).unwrap().retry_at,
            reset
        );
    }

    #[test]
    fn session_invalid_classifier_matches_lookup_failures_only() {
        for line in [
            "2026-12-11T04:45:32.630081Z ERROR codex_core::session: failed to record rollout items: thread 00000000-0000-0000-0000-000000000001 not found",
            "thread not found", "session old-session not found", "session id: missing-session does not exist",
            "unknown thread id", "no rollout found for thread id missing", "threadNotFound", "session_not_found",
        ] {
            assert_eq!(classify_session_invalid_error(line).as_deref(), Some(line));
        }
        for line in [
            "model not found",
            "file not found",
            "network 404",
            "invalid session token",
            "MCP server: session not found",
            "session completed normally",
        ] {
            assert!(classify_session_invalid_error(line).is_none(), "{line}");
        }
    }

    #[test]
    fn session_owners_cannot_be_rebound_and_default_environment_is_distinct() {
        let f = Fixture::new();
        f.accounts(&["a", "b"]);
        f.0.remember_session("a-session".into(), "a".into())
            .unwrap();
        assert!(f
            .0
            .remember_session("a-session".into(), "b".into())
            .is_err());
        assert!(f
            .0
            .resume_for(Some("a-session"), DEFAULT_ENVIRONMENT)
            .unwrap()
            .is_none());
        f.0.remember_session("default-session".into(), DEFAULT_ENVIRONMENT.into())
            .unwrap();
        assert_eq!(
            f.0.resume_for(Some("default-session"), DEFAULT_ENVIRONMENT)
                .unwrap()
                .as_deref(),
            Some("default-session")
        );
        assert!(f
            .0
            .resume_for(Some("default-session"), "a")
            .unwrap()
            .is_none());
        assert_eq!(
            f.0.resume_for(Some("legacy-default"), DEFAULT_ENVIRONMENT)
                .unwrap()
                .as_deref(),
            Some("legacy-default")
        );
        f.0.forget_session("a-session").unwrap();
        assert!(f.0.session_owner("a-session").unwrap().is_none());
    }

    #[test]
    fn status_and_summary_refresh_auth_cooldown_and_disabled_accounts() {
        let f = Fixture::new();
        f.accounts(&["missing", "ready", "exhausted", "disabled", "recovered"]);
        let missing_auth = f.0.home("missing").unwrap().join("auth.json");
        fs::remove_file(&missing_auth).unwrap();
        f.0.mark_exhausted("exhausted", Utc::now().timestamp() + 3600)
            .unwrap();
        f.0.mark_exhausted("recovered", Utc::now().timestamp() - 1)
            .unwrap();
        f.0.configure(Some(PoolAction::Enable {
            name: "disabled".into(),
            enabled: false,
        }))
        .unwrap();
        let view: PoolView = f.0.configure(None).unwrap().into();
        assert_eq!((view.available_count, view.total_count), (2, 5));
        assert_eq!(
            view.accounts.iter().map(|a| a.status).collect::<Vec<_>>(),
            [
                "not_logged_in",
                "available",
                "exhausted",
                "disabled",
                "available"
            ]
        );
        assert!(!view.accounts[0].logged_in);
        assert!(view.accounts[3].logged_in);
        assert!(view.accounts[2].account.exhausted_until.unwrap() > Utc::now().timestamp());
        fs::write(&missing_auth, "{}").unwrap();
        assert_eq!(f.0.configure(None).unwrap()[0].status, "not_logged_in");
        fs::write(
            &missing_auth,
            r#"{"tokens":{"access_token":"fixture-access","refresh_token":"fixture-refresh"}}"#,
        )
        .unwrap();
        let refreshed: PoolView = f.0.configure(None).unwrap().into();
        assert_eq!((refreshed.available_count, refreshed.total_count), (3, 5));
        assert!(refreshed.accounts[0].logged_in);
        let empty = PoolView::from(Vec::new());
        assert_eq!((empty.available_count, empty.total_count), (0, 0));
    }

    #[cfg(windows)]
    #[test]
    fn login_command_scopes_home_and_quotes_resolved_cli() {
        let f = Fixture::new();
        f.accounts(&["a"]);
        assert!(f.0.configured_home("unknown").is_err());
        let home = f.0.configured_home("a").unwrap();
        let command = login_command(Path::new("C:\\Codex tools\\quote'cli.exe"), &home, "a");
        assert_eq!(command.get_program(), "pwsh.exe");
        assert!(command.get_args().any(|a| a == "-NoExit"));
        assert_eq!(command.get_current_dir(), Some(home.as_path()));
        assert!(command
            .get_envs()
            .any(|(k, v)| k == "CODEX_HOME" && v == Some(home.as_os_str())));
        let script = command.get_args().last().unwrap().to_string_lossy();
        assert!(script.contains("& 'C:\\Codex tools\\quote''cli.exe'"));
        assert!(script.ends_with("-c cli_auth_credentials_store=file login"));
    }

    #[test]
    fn manual_probe_command_uses_only_selected_auth_and_no_shared_mcp_config() {
        let f = Fixture::new();
        f.accounts(&["a"]);
        let home = f.0.home("a").unwrap();
        let command = probe_command(Path::new("codex.exe"), &home);
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        for expected in [
            "exec",
            "--ignore-user-config",
            "--ephemeral",
            "--json",
            "read-only",
            "cli_auth_credentials_store=file",
        ] {
            assert!(args.iter().any(|arg| arg == expected), "{expected}");
        }
        assert!(!args.iter().any(|arg| arg == "resume"));
        assert_eq!(command.as_std().get_current_dir(), Some(home.as_path()));
        assert!(command
            .as_std()
            .get_envs()
            .any(|(k, v)| k == "CODEX_HOME" && v == Some(home.as_os_str())));
    }

    #[test]
    fn probe_requires_completed_turn_and_reports_real_failure_reason() {
        assert!(probe_result(true, r#"{"type":"turn.completed"}"#, "").success);
        assert!(!probe_result(true, "OK", "").success);
        assert!(!probe_result(false, r#"{"type":"turn.completed"}"#, "").success);
        let error = r#"{"type":"turn.failed","error":{"message":"usage limit reached"}}"#;
        let result = probe_result(true, error, "");
        assert!(!result.success);
        assert!(result.detail.contains("usage limit reached"));
        assert!(probe_result(false, "", "connection reset")
            .detail
            .contains("connection reset"));
        assert!(
            probe_result(
                true,
                "{\"type\":\"error\",\"message\":\"retrying\"}\n{\"type\":\"turn.completed\"}",
                ""
            )
            .success
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn probe_process_handles_output_and_terminates_on_timeout_without_real_codex() {
        let mut command = tokio::process::Command::new("powershell.exe");
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                r#"'{"type":"turn.completed"}'"#,
            ])
            .creation_flags(0x0800_0000)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        assert!(
            wait_for_probe(command.kill_on_drop(true).spawn().unwrap(), std::time::Duration::from_secs(10))
                .await
                .unwrap()
                .success
        );
        let mut sleeping = tokio::process::Command::new("powershell.exe");
        sleeping
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep 60",
            ])
            .creation_flags(0x0800_0000)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let start = std::time::Instant::now();
        assert!(wait_for_probe(sleeping.kill_on_drop(true).spawn().unwrap(), std::time::Duration::from_millis(200))
            .await
            .err()
            .unwrap()
            .contains("验证超时"));
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn selects_in_priority_order_skips_unavailable_and_tries_each_once() {
        let f = Fixture::new();
        f.accounts(&["disabled", "empty", "cooling", "first", "second"]);
        f.0.configure(Some(PoolAction::Enable {
            name: "disabled".into(),
            enabled: false,
        }))
        .unwrap();
        fs::write(f.0.home("empty").unwrap().join("auth.json"), "{}").unwrap();
        f.0.mark_exhausted("cooling", Utc::now().timestamp() + 3600)
            .unwrap();
        let mut tried = HashSet::new();
        assert_eq!(f.0.next_account(&mut tried).unwrap().unwrap().name, "first");
        assert_eq!(
            f.0.next_account(&mut tried).unwrap().unwrap().name,
            "second"
        );
        assert!(f.0.next_account(&mut tried).unwrap().is_none());
        assert_eq!(tried.len(), 2);
        for name in ["first", "second"] {
            f.0.mark_exhausted(name, Utc::now().timestamp() + 3600)
                .unwrap();
        }
        assert!(f.0.next_account(&mut HashSet::new()).unwrap().is_none());
        let report = f.0.unavailable_report().unwrap();
        assert!(
            report.contains("first：额度耗尽；预计恢复")
                && report.contains("second：额度耗尽；预计恢复")
        );
    }

    #[test]
    fn state_survives_restart_resume_is_account_scoped_and_recovery_is_automatic() {
        let f = Fixture::new();
        f.accounts(&["a", "b"]);
        f.0.remember_session("session-a".into(), "a".into())
            .unwrap();
        f.0.mark_exhausted("a", Utc::now().timestamp() + 3600)
            .unwrap();
        let restarted = AccountStore {
            root: f.0.root.clone(),
        };
        assert_eq!(
            restarted
                .resume_for(Some("session-a"), "a")
                .unwrap()
                .as_deref(),
            Some("session-a")
        );
        assert!(restarted
            .resume_for(Some("session-a"), "b")
            .unwrap()
            .is_none());
        assert!(restarted
            .resume_for(Some("legacy-unowned"), "a")
            .unwrap()
            .is_none());
        assert_eq!(
            restarted
                .next_account(&mut HashSet::new())
                .unwrap()
                .unwrap()
                .name,
            "b"
        );
        restarted
            .configure(Some(PoolAction::Restore { name: "a".into() }))
            .unwrap();
        assert_eq!(
            restarted
                .next_account(&mut HashSet::new())
                .unwrap()
                .unwrap()
                .name,
            "a"
        );
        restarted
            .mark_exhausted("a", Utc::now().timestamp() - 1)
            .unwrap();
        assert_eq!(
            restarted
                .next_account(&mut HashSet::new())
                .unwrap()
                .unwrap()
                .name,
            "a"
        );
        restarted
            .configure(Some(PoolAction::Move {
                name: "b".into(),
                delta: -1,
            }))
            .unwrap();
        assert_eq!(
            restarted
                .next_account(&mut HashSet::new())
                .unwrap()
                .unwrap()
                .name,
            "b"
        );
        restarted
            .configure(Some(PoolAction::Remove { name: "b".into() }))
            .unwrap();
        assert!(has_auth(&restarted.home("b").unwrap()));
    }

    #[test]
    fn sync_copies_only_config_and_skills_without_writing_back_or_touching_auth() {
        let f = Fixture::new();
        f.accounts(&["a"]);
        let source = f.0.root.join("main-fixture");
        fs::create_dir_all(source.join("skills/demo")).unwrap();
        fs::write(
            source.join("config.toml"),
            "[mcp_servers.demo]\ncommand='demo'",
        )
        .unwrap();
        fs::write(source.join("skills/demo/SKILL.md"), "version one").unwrap();
        fs::write(source.join("auth.json"), "must not copy").unwrap();
        f.0.sync("a", &source).unwrap();
        let home = f.0.home("a").unwrap();
        assert!(has_auth(&home));
        assert_eq!(
            fs::read(home.join("config.toml")).unwrap(),
            fs::read(source.join("config.toml")).unwrap()
        );
        fs::write(home.join("config.toml"), "account-only").unwrap();
        assert_ne!(
            fs::read(home.join("config.toml")).unwrap(),
            fs::read(source.join("config.toml")).unwrap()
        );
        fs::remove_file(source.join("skills/demo/SKILL.md")).unwrap();
        fs::write(source.join("skills/demo/new.txt"), "version two").unwrap();
        f.0.sync("a", &source).unwrap();
        assert!(!home.join("skills/demo/SKILL.md").exists());
        assert_eq!(
            fs::read_to_string(home.join("skills/demo/new.txt")).unwrap(),
            "version two"
        );
        assert!(has_auth(&home));
    }

    #[test]
    fn rejects_path_escape_reserved_names_and_main_home() {
        let f = Fixture::new();
        for name in ["", "..", "../escape", "a/b", "CON", "Lpt1", "name.", "a b"] {
            assert!(f.0.home(name).is_err());
        }
        let protected = AccountStore {
            root: main_codex_home().unwrap().join("codex-accounts"),
        };
        assert!(protected.load().is_err());
        assert!(!f.0.configured().unwrap());
        fs::write(f.0.root.join("pool.json"), "corrupt").unwrap();
        assert!(f.0.configured().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn copied_login_command_scopes_home_to_child_and_quotes_paths() {
        let f = Fixture::new();
        f.accounts(&["a"]);
        let command = &f.0.configure(None).unwrap()[0].login_command;
        // Substitute a print for login; never invoke a real Codex or read real credentials.
        let command = command.replace(
            "codex -c cli_auth_credentials_store=file login",
            "Write-Output $env:CODEX_HOME",
        );
        let script = format!("{command}; Write-Output ('parent=' + $env:CODEX_HOME)");
        let output = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .env("CODEX_HOME", "parent-fixture")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(&f.0.home("a").unwrap().display().to_string()),
            "{stdout}"
        );
        assert!(stdout.contains("parent=parent-fixture"), "{stdout}");
    }
}
