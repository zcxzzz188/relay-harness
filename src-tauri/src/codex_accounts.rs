use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Local, NaiveDateTime, NaiveTime, TimeZone, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

static POOL_LOCK: Mutex<()> = Mutex::new(());
pub const CONTINUATION_NOTICE: &str = "上一次尝试因 Codex 账号额度耗尽中断，工作区文件可能已改一半。先检查 git diff 和相关文件的现状，再接着完成本步骤；不要从头重做已经完成的部分。以下仍是本次任务原有的上下文与要求。";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    pub enabled: bool,
    pub exhausted_until: Option<i64>,
}

#[derive(Default, Serialize, Deserialize)]
struct Pool {
    accounts: Vec<Account>,
    #[serde(default)]
    session_accounts: HashMap<String, String>,
}

#[derive(Serialize)]
pub struct AccountView {
    #[serde(flatten)]
    account: Account,
    directory: String,
    status: &'static str,
    login_command: String,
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
        if a.exhausted_until.is_some_and(|until| until > now) {
            return Ok("exhausted");
        }
        Ok("available")
    }

    pub fn configure(&self, action: Option<PoolAction>) -> Result<Vec<AccountView>, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let mut pool = self.load()?;
        if let Some(action) = action {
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
                        exhausted_until: None,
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
                        PoolAction::Restore { .. } => pool.accounts[i].exhausted_until = None,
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

    pub fn next_account(&self, tried: &mut HashSet<String>) -> Result<Option<Account>, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        for a in self.load()?.accounts {
            if !tried.contains(&a.name) && self.status(&a, Utc::now().timestamp())? == "available" {
                tried.insert(a.name.clone());
                return Ok(Some(a));
            }
        }
        Ok(None)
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
                    .is_some_and(|name| name == account)
            })
            .map(str::to_owned))
    }

    pub fn remember_session(&self, session: String, account: String) -> Result<(), String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let mut pool = self.load()?;
        pool.session_accounts.insert(session, account);
        self.save(&pool)
    }

    pub fn mark_exhausted(&self, name: &str, until: i64) -> Result<(), String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let mut pool = self.load()?;
        let account = pool
            .accounts
            .iter_mut()
            .find(|a| a.name == name)
            .ok_or("执行中的账号已移出账号池，停止切换")?;
        account.exhausted_until = Some(until);
        self.save(&pool)
    }

    pub fn unavailable_report(&self) -> Result<String, String> {
        let _lock = POOL_LOCK.lock().map_err(io_error)?;
        let mut lines =
            vec!["Codex 账号池无可用账号，本步骤已停止（本步已尝试的账号不再重试）：".into()];
        for a in self.load()?.accounts {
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
                    .and_then(|t| DateTime::from_timestamp(t, 0))
                    .map(|t| t
                        .with_timezone(&Local)
                        .format("%Y-%m-%d %H:%M:%S %:z")
                        .to_string())
                    .unwrap_or_else(|| "无（需启用或登录）".into())
            ));
        }
        Ok(lines.join("\n"))
    }
}

pub fn classify_quota_error(error: &str, now: i64) -> Option<QuotaError> {
    for line in error.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("mcp") {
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
        let short_rate_limit = !usage && rate;
        let retry_at =
            parse_reset_time(error, now).unwrap_or(now + if short_rate_limit { 60 } else { 3600 });
        return Some(QuotaError {
            raw_line: line.to_string(),
            retry_at,
            short_rate_limit,
        });
    }
    None
}

fn parse_reset_time(line: &str, now: i64) -> Option<i64> {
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
    let relative = Regex::new(r#"(?i)(?:try again|retry|resets?) in ([^";\r\n]+)"#).unwrap();
    if let Some(c) = relative.captures(line) {
        let units =
            Regex::new(r"(?i)(\d{1,6})\s*(hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b")
                .unwrap();
        let seconds: i64 = units
            .captures_iter(&c[1])
            .map(|m| {
                m[1].parse::<i64>().unwrap_or(0).saturating_mul(
                    match &m[2].to_ascii_lowercase()[..1] {
                        "h" => 3600,
                        "m" => 60,
                        _ => 1,
                    },
                )
            })
            .sum();
        if seconds > 0 {
            return Some(now.saturating_add(seconds));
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

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(AccountStore);

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "harness-codex-pool ' fixture-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&root).unwrap();
            Self(AccountStore { root })
        }

        fn accounts(&self, names: &[&str]) {
            let mut pool = Pool::default();
            for name in names {
                pool.accounts.push(Account {
                    name: name.to_string(),
                    enabled: true,
                    exhausted_until: None,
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
            assert_eq!(q.retry_at, now + 3600);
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
