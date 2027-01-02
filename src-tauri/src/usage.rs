//! Official quota queries. Credentials stay inside the provider CLI.
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

static CACHE: LazyLock<Mutex<HashMap<PathBuf, (u64, Option<Usage>)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
// SyncUsage joins both providers. Only serialize refreshes of the same provider.
pub static CODEX_REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static GEMINI_REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Debug, Serialize)]
pub struct Window {
    pub group: String,
    pub window: String,
    pub used_percent: Option<f64>,
    pub remaining_amount: Option<f64>,
    pub resets_at: Option<i64>,
    pub disabled: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Usage {
    pub source: String,
    pub checked_at: i64,
    pub updated_at: Option<i64>,
    pub windows: Vec<Window>,
    pub available: Option<bool>,
    pub retry_at: Option<i64>,
    pub error: Option<String>,
}

impl Usage {
    fn success(source: &str, windows: Vec<Window>, available: Option<bool>) -> Self {
        let now = Utc::now().timestamp();
        let retry_at = windows
            .iter()
            .filter(|w| !w.disabled && w.used_percent.is_some_and(|p| p >= 100.0))
            .filter_map(|w| w.resets_at)
            .max();
        Self {
            source: source.into(),
            checked_at: now,
            updated_at: Some(now),
            windows,
            available,
            retry_at,
            error: None,
        }
    }
    pub fn fresh(&self) -> bool {
        Utc::now().timestamp() - self.checked_at < if self.error.is_some() { 15 } else { 60 }
    }
}

pub fn cached(key: &Path) -> Option<Usage> {
    CACHE.lock().unwrap().get(key).and_then(|(_, u)| u.clone())
}
pub fn generation(key: &Path) -> u64 {
    CACHE.lock().unwrap().get(key).map_or(0, |(g, _)| *g)
}
pub fn put(key: PathBuf, usage: Usage) {
    CACHE.lock().unwrap().entry(key).or_default().1 = Some(usage);
}
pub fn invalidate(key: &Path) {
    let mut cache = CACHE.lock().unwrap();
    let entry = cache.entry(key.to_path_buf()).or_default();
    entry.0 += 1;
    entry.1 = None;
}

fn unavailable(key: &Path, source: &str, error: String) -> Usage {
    let old = cached(key);
    Usage {
        source: source.into(),
        checked_at: Utc::now().timestamp(),
        updated_at: old.as_ref().and_then(|u| u.updated_at),
        windows: old.map(|u| u.windows).unwrap_or_default(),
        available: None,
        retry_at: None,
        error: Some(error),
    }
}

pub fn parse_codex(value: &Value) -> Result<Usage, String> {
    let limits = value
        .pointer("/rateLimitsByLimitId/codex")
        .or_else(|| value.get("rateLimits"))
        .filter(|v| v.is_object())
        .ok_or("官方未返回 Codex 用量")?;
    let mut windows = Vec::new();
    for name in ["primary", "secondary"] {
        if let Some(w) = limits.get(name).filter(|w| w.is_object()) {
            let window = match w.get("windowDurationMins").and_then(Value::as_i64) {
                Some(300) => "5h".into(),
                Some(10080) => "weekly".into(),
                Some(n) => format!("{n} 分钟"),
                None => "未知窗口".into(),
            };
            windows.push(Window {
                group: "Codex".into(),
                window,
                used_percent: w
                    .get("usedPercent")
                    .and_then(Value::as_f64)
                    .filter(|p| p.is_finite() && (0.0..=100.0).contains(p)),
                remaining_amount: None,
                resets_at: w.get("resetsAt").and_then(Value::as_i64),
                disabled: false,
            });
        }
    }
    let available = value
        .get("ordinaryUsageAllowed")
        .and_then(Value::as_bool)
        .or_else(|| {
            if limits.get("spendControlReached").and_then(Value::as_bool) == Some(true)
                || limits
                    .get("rateLimitReachedType")
                    .is_some_and(|v| !v.is_null())
            {
                return Some(false);
            }
            if windows
                .iter()
                .any(|w| w.used_percent.is_some_and(|p| p >= 100.0))
            {
                Some(false)
            } else if ["5h", "weekly"].iter().all(|n| {
                windows
                    .iter()
                    .any(|w| w.window == *n && w.used_percent.is_some())
            }) {
                Some(true)
            } else {
                None
            }
        });
    Ok(Usage::success(
        "Codex 官方 account/rateLimits/read",
        windows,
        available,
    ))
}

pub const GEMINI_MODELS_POOL: &str = "Gemini Models";
pub const PARTNER_MODELS_POOL: &str = "Claude and GPT models";

pub fn gemini_pool_for_model(model: Option<&str>) -> &'static str {
    let lower = model.unwrap_or_default().trim().to_ascii_lowercase();
    if lower.starts_with("claude-") || lower.starts_with("gpt-") {
        PARTNER_MODELS_POOL
    } else {
        GEMINI_MODELS_POOL
    }
}

pub fn gemini_pool_label(pool: &str) -> &'static str {
    if pool.eq_ignore_ascii_case(PARTNER_MODELS_POOL) {
        "伙伴模型池"
    } else if pool.eq_ignore_ascii_case(GEMINI_MODELS_POOL) {
        "Gemini 模型池"
    } else {
        "Gemini"
    }
}

pub fn gemini_pool_availability(
    usage: Option<&Usage>,
    pool: &str,
    now: i64,
    verified: bool,
) -> Result<crate::quota::Availability, String> {
    use crate::quota::Availability;
    let label = gemini_pool_label(pool).to_owned();
    let Some(usage) = usage else {
        return Ok(if verified {
            Availability::Waiting {
                account: label,
                reset_at: None,
                unknown: true,
            }
        } else {
            Availability::Unavailable
        });
    };
    if let Some(err) = &usage.error {
        return Err(err.clone());
    }
    if verified && !usage.fresh() {
        return Ok(Availability::Waiting {
            account: label,
            reset_at: None,
            unknown: true,
        });
    }
    let active: Vec<&Window> = usage
        .windows
        .iter()
        .filter(|w| w.group.eq_ignore_ascii_case(pool) && !w.disabled)
        .collect();
    if active.is_empty() {
        return Ok(if verified {
            Availability::Waiting {
                account: label,
                reset_at: None,
                unknown: true,
            }
        } else {
            Availability::Unavailable
        });
    }
    let mut exhausted = false;
    let mut reset_at: Option<i64> = None;
    let mut unknown = false;
    let mut all_known = true;
    for w in &active {
        let empty = w.used_percent.is_some_and(|p| p >= 100.0)
            || w.remaining_amount.is_some_and(|a| a <= 0.0);
        if empty {
            exhausted = true;
            if let Some(t) = w.resets_at.filter(|&t| t > now) {
                reset_at = Some(reset_at.map_or(t, |prior| prior.max(t)));
            } else {
                unknown = true;
            }
        } else if w.used_percent.is_none() && !w.remaining_amount.is_some_and(|a| a > 0.0) {
            all_known = false;
        }
    }
    if exhausted {
        return Ok(Availability::Waiting {
            account: label,
            reset_at,
            unknown,
        });
    }
    if all_known {
        Ok(Availability::Ready)
    } else if verified {
        Ok(Availability::Waiting {
            account: label,
            reset_at: None,
            unknown: true,
        })
    } else {
        Ok(Availability::Unavailable)
    }
}

pub fn parse_gemini(value: &Value) -> Result<Usage, String> {
    let groups = value
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .ok_or("agy 未返回官方用量明细")?;
    let mut windows = Vec::new();
    for g in groups {
        let group = g
            .get("name")
            .and_then(Value::as_str)
            .ok_or("agy 用量缺少模型池名称")?;
        for w in g
            .get("buckets")
            .and_then(Value::as_array)
            .ok_or("agy 用量缺少额度窗口")?
        {
            let fraction = w
                .get("remaining_fraction")
                .and_then(Value::as_f64)
                .filter(|p| p.is_finite() && (0.0..=1.0).contains(p));
            windows.push(Window {
                group: group.into(),
                window: w
                    .get("window")
                    .and_then(Value::as_str)
                    .unwrap_or("未知窗口")
                    .into(),
                used_percent: fraction.map(|p| (1.0 - p) * 100.0),
                remaining_amount: w.get("remaining_amount").and_then(Value::as_f64),
                resets_at: w
                    .get("reset_time")
                    .and_then(Value::as_str)
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| t.timestamp()),
                disabled: w.get("disabled").and_then(Value::as_bool).unwrap_or(false),
            });
        }
    }
    if windows.is_empty() {
        return Err("agy 未返回额度窗口".into());
    }
    Ok(Usage::success(
        "Antigravity 官方 agy usage --json",
        windows,
        None,
    ))
}

async fn codex_query(store: &crate::codex_accounts::AccountStore, name: &str, binary: &Path, home: &Path) -> Result<Usage, String> {
    let mut command = tokio::process::Command::new(binary);
    command
        .args([
            "-c",
            "cli_auth_credentials_store=file",
            "app-server",
            "--stdio",
        ])
        .env("CODEX_HOME", home)
        .current_dir(home)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = store.with_enabled(name, || {
        command.spawn().map_err(|_| "无法启动 Codex 官方用量查询".to_string())
    })?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(25), async {
        let mut stdin = child.stdin.take().ok_or("无法打开用量查询输入")?;
        let mut lines = BufReader::new(child.stdout.take().ok_or("无法打开用量查询输出")?).lines();
        stdin.write_all(format!("{}\n", json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"harness_usage","version":env!("CARGO_PKG_VERSION")}}})).as_bytes()).await.map_err(|_| "用量查询写入失败")?;
        while let Some(line) = lines.next_line().await.map_err(|_| "用量查询读取失败")? {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            match v.get("id").and_then(Value::as_i64) {
                Some(1) => {
                    if v.get("error").is_some() { return Err("Codex 用量查询初始化失败".to_string()); }
                    store.with_enabled(name, || Ok(()))?;
                    stdin.write_all(b"{\"method\":\"initialized\"}\n{\"id\":2,\"method\":\"account/rateLimits/read\"}\n").await.map_err(|_| "用量查询写入失败")?;
                }
                Some(2) => return v.get("result").ok_or_else(|| "Codex 官方用量查询失败（登录、网络或服务异常）".to_string()).and_then(parse_codex),
                _ => {}
            }
        }
        Err("Codex 用量查询提前结束".to_string())
    }).await.unwrap_or_else(|_| Err("Codex 官方用量查询超时（25 秒）".into()));
    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}

pub async fn query_codex(store: &crate::codex_accounts::AccountStore, name: &str, home: &Path) -> Usage {
    let result = match crate::agent::resolve_cli_binary(crate::models::AgentKind::Gpt) {
        Some(binary) => codex_query(store, name, &binary, home).await,
        None => Err("未找到 Codex CLI".into()),
    };
    result.unwrap_or_else(|e| unavailable(home, "Codex 官方 account/rateLimits/read", e))
}

const VERIFY_ACCOUNT: &str = "Google 要求验证当前账号，请在电脑上完成 Antigravity 账号验证后重试";
const SIGN_IN: &str = "Antigravity 未登录，请在电脑上登录后重试";
const INELIGIBLE: &str = "当前账号没有 Antigravity 使用资格";
const DENIED: &str = "Antigravity 拒绝访问官方用量";
const QUERY_FAILED: &str = "agy 官方用量查询失败，未提供可显示的原因";

// agy diagnostics may contain a personal verification URL. Never forward the raw output.
fn agy_failure(stderr: &[u8], stdout: &[u8]) -> &'static str {
    let text = format!("{} {}", String::from_utf8_lossy(stderr), String::from_utf8_lossy(stdout))
        .to_ascii_lowercase();
    if text.contains("validation_required") || text.contains("verify your account") {
        VERIFY_ACCOUNT
    } else if text.contains("not logged into antigravity") {
        SIGN_IN
    } else if text.contains("not eligible for antigravity") {
        INELIGIBLE
    } else if text.contains("permission_denied") {
        DENIED
    } else {
        QUERY_FAILED
    }
}

pub(crate) fn gemini_failure_reason(usage: &Usage) -> Option<&str> {
    usage.error.as_deref().map(|reason| match reason {
        VERIFY_ACCOUNT | SIGN_IN | INELIGIBLE | DENIED | "未找到 agy CLI"
        | "agy 官方用量查询超时（25 秒）" | "无法启动 agy 用量查询"
        | "agy 用量响应不是有效 JSON" | "agy 未返回官方用量明细"
        | "agy 用量缺少模型池名称" | "agy 用量缺少额度窗口" | "agy 未返回额度窗口" => reason,
        _ => QUERY_FAILED,
    })
}

fn gemini_key() -> PathBuf {
    crate::config::resolve_data_dir().join("gemini-official-usage")
}
pub fn cached_gemini() -> Option<Usage> {
    cached(&gemini_key())
}

pub async fn refresh_gemini(force: bool) -> Usage {
    let key = gemini_key();
    let _lock = GEMINI_REFRESH_LOCK.lock().await;
    if !force {
        if let Some(u) = cached(&key).filter(Usage::fresh) {
            return u;
        }
    }
    let result = async {
        let binary = crate::agent::resolve_cli_binary(crate::models::AgentKind::Gemini)
            .ok_or("未找到 agy CLI")?;
        let mut command = tokio::process::Command::new(binary);
        command
            .args(["usage", "--json"])
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let out = tokio::time::timeout(std::time::Duration::from_secs(25), command.output())
            .await
            .map_err(|_| "agy 官方用量查询超时（25 秒）")?
            .map_err(|_| "无法启动 agy 用量查询")?;
        if !out.status.success() {
            return Err(agy_failure(&out.stderr, &out.stdout).to_string());
        }
        let v = serde_json::from_slice(&out.stdout).map_err(|_| "agy 用量响应不是有效 JSON")?;
        parse_gemini(&v)
    }
    .await;
    let usage = result.unwrap_or_else(|e| {
        let mut failed = unavailable(&key, "Antigravity 官方 agy usage --json", e);
        failed.windows.clear();
        failed
    });
    put(key, usage.clone());
    usage
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn slow_gemini_does_not_block_codex_refresh() {
        let pool = crate::codex_accounts::tests::Fixture::new();
        pool.accounts(&[]);
        let _slow_gemini = GEMINI_REFRESH_LOCK.lock().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), pool.0.refresh_usage(true))
            .await.expect("Codex queued behind Gemini").unwrap();
    }

    #[test]
    fn codex_official_recovery_and_missing_data() {
        let u = parse_codex(&json!({"ordinaryUsageAllowed":true,"rateLimits":{"primary":{"usedPercent":10,"windowDurationMins":300},"secondary":{"usedPercent":2,"windowDurationMins":10080}}})).unwrap();
        assert_eq!(u.available, Some(true));
        assert_eq!(u.windows[0].window, "5h");
        assert_eq!(
            parse_codex(&json!({"rateLimits":{}})).unwrap().available,
            None
        );
        assert!(parse_codex(&json!({})).is_err());
        let u = parse_codex(&json!({"rateLimits":{"primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":123},"secondary":{"usedPercent":100,"windowDurationMins":10080,"resetsAt":456}}})).unwrap();
        assert_eq!(u.available, Some(false));
        assert_eq!(u.retry_at, Some(456));
    }
    #[test]
    fn agy_diagnostics_keep_account_verification_but_never_the_link() {
        let stderr = b"Error: Eligibility check failed: Your current account is not eligible for Antigravity. Verify your account to continue. https://accounts.google.com/?private";
        assert_eq!(agy_failure(stderr, b""), VERIFY_ACCOUNT);
        assert_eq!(agy_failure(b"", br#"{"reason":"VALIDATION_REQUIRED"}"#), VERIFY_ACCOUNT);
        assert_eq!(agy_failure(b"You are not logged into Antigravity.", b""), SIGN_IN);
        assert_eq!(agy_failure(b"private", b""), QUERY_FAILED);
        assert_eq!(agy_failure(b"PERMISSION_DENIED", b""), DENIED);
    }

    #[test]
    fn gemini_distinguishes_pools_disabled_and_unknown() {
        let u = parse_gemini(&json!({"command":{"data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0,"reset_time":"2026-12-13T11:57:44Z"},{"window":"5h","disabled":true}]},{"name":"Claude and GPT models","buckets":[{"window":"weekly","remaining_fraction":1},{"window":"5h"}]}]}}})).unwrap();
        assert_eq!(u.windows.len(), 4);
        assert_eq!(u.windows[0].used_percent, Some(100.0));
        assert!(u.windows[1].disabled);
        assert_eq!(u.windows[3].used_percent, None);
        assert_ne!(u.windows[0].group, u.windows[2].group);
    }

    #[test]
    fn gemini_pool_availability_isolates_pools_and_requires_fresh_verified_data() {
        use crate::quota::Availability;
        assert_eq!(gemini_pool_for_model(None), GEMINI_MODELS_POOL);
        assert_eq!(gemini_pool_for_model(Some("gemini-4-neon")), GEMINI_MODELS_POOL);
        assert_eq!(gemini_pool_for_model(Some("claude-opus-5.5")), PARTNER_MODELS_POOL);
        assert_eq!(gemini_pool_for_model(Some("gpt-oss-120b")), PARTNER_MODELS_POOL);

        let now = chrono::DateTime::parse_from_rfc3339("2026-12-27T17:00:00Z")
            .unwrap()
            .timestamp();
        let r5h = chrono::DateTime::parse_from_rfc3339("2026-12-27T21:43:15Z")
            .unwrap()
            .timestamp();
        let rweek = chrono::DateTime::parse_from_rfc3339("2027-01-03T16:43:15Z")
            .unwrap()
            .timestamp();
        let mut usage = parse_gemini(&json!({
            "command": {"data": {"groups": [
                {"name": "Gemini Models", "buckets": [
                    {"window": "weekly", "remaining_fraction": 0.95, "reset_time": "2027-01-03T16:43:15Z"},
                    {"window": "5h", "remaining_fraction": 0.0, "reset_time": "2026-12-27T21:43:15Z"}
                ]},
                {"name": "Claude and GPT models", "buckets": [
                    {"window": "weekly", "remaining_fraction": 1.0},
                    {"window": "5h", "remaining_fraction": 1.0}
                ]}
            ]}}
        }))
        .unwrap();

        assert_eq!(
            gemini_pool_availability(Some(&usage), GEMINI_MODELS_POOL, now, true),
            Ok(Availability::Waiting {
                account: "Gemini 模型池".into(),
                reset_at: Some(r5h),
                unknown: false,
            })
        );
        assert_eq!(
            gemini_pool_availability(Some(&usage), PARTNER_MODELS_POOL, now, true),
            Ok(Availability::Ready)
        );

        // Both windows exhausted -> wait for the latest reset timestamp.
        usage.windows[0].used_percent = Some(100.0);
        assert_eq!(
            gemini_pool_availability(Some(&usage), GEMINI_MODELS_POOL, now, true),
            Ok(Availability::Waiting {
                account: "Gemini 模型池".into(),
                reset_at: Some(rweek),
                unknown: false,
            })
        );

        // Missing data or stale cache cannot certify recovery.
        usage.windows[0].used_percent = Some(10.0);
        usage.windows[1].used_percent = None;
        assert_eq!(
            gemini_pool_availability(Some(&usage), GEMINI_MODELS_POOL, now, true),
            Ok(Availability::Waiting {
                account: "Gemini 模型池".into(),
                reset_at: None,
                unknown: true,
            })
        );
        assert_eq!(
            gemini_pool_availability(Some(&usage), GEMINI_MODELS_POOL, now, false),
            Ok(Availability::Unavailable)
        );

        usage.windows[1].used_percent = Some(10.0);
        assert_eq!(
            gemini_pool_availability(Some(&usage), GEMINI_MODELS_POOL, now, true),
            Ok(Availability::Ready)
        );
        usage.checked_at -= 120;
        assert_eq!(
            gemini_pool_availability(Some(&usage), GEMINI_MODELS_POOL, now, true),
            Ok(Availability::Waiting {
                account: "Gemini 模型池".into(),
                reset_at: None,
                unknown: true,
            })
        );

        usage.error = Some("agy 官方用量查询失败".into());
        assert!(gemini_pool_availability(Some(&usage), GEMINI_MODELS_POOL, now, true).is_err());
    }
}
