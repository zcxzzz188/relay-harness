use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::agent;
use crate::models::{AgentCapability, AgentKind, AppConfig};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static LAST_LIVE_REFRESH: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
pub(crate) fn reset_live_refresh_for_test() {
    if let Ok(mut guard) = LAST_LIVE_REFRESH.lock() {
        *guard = None;
    }
}

pub(crate) fn recently_refreshed(max_age: Duration) -> bool {
    LAST_LIVE_REFRESH
        .lock()
        .ok()
        .and_then(|guard| *guard)
        .is_some_and(|at| at.elapsed() < max_age)
}

fn mark_live_refreshed() {
    if let Ok(mut guard) = LAST_LIVE_REFRESH.lock() {
        *guard = Some(Instant::now());
    }
}

fn per_account_query_timeout(remaining: Duration, attempts_left: usize) -> Duration {
    if attempts_left > 1 {
        remaining.min(Duration::from_secs(12))
    } else {
        remaining
    }
}



/// Canonical ordering for effort levels from lowest to highest.
pub fn effort_rank(level: &str) -> usize {
    match level.trim().to_ascii_lowercase().as_str() {
        "none" => 0,
        "minimal" => 1,
        "low" => 2,
        "medium" => 3,
        "high" => 4,
        "xhigh" => 5,
        "max" => 6,
        "ultra" => 7,
        _ => 100,
    }
}

pub fn sort_efforts(efforts: &mut Vec<String>) {
    let mut seen = HashSet::new();
    efforts.retain(|e| {
        let k = e.trim().to_ascii_lowercase();
        !k.is_empty() && seen.insert(k)
    });
    efforts.sort_by(|a, b| effort_rank(a).cmp(&effort_rank(b)).then_with(|| a.cmp(b)));
}

pub fn default_capabilities() -> Vec<AgentCapability> {
    vec![
        default_gemini_capability(Some("尚未查询，显示默认值".to_string())),
        default_deepseek_capability(Some("尚未查询，显示默认值".to_string())),
        default_gpt_capability(Some("尚未查询，显示默认值".to_string())),
    ]
}

/// One capability map is shared by settings, UI takeover and email validation.
pub fn efforts_for_model<'a>(cap: &'a AgentCapability, model: &str) -> &'a [String] {
    cap.model_efforts.get(model.trim()).map(Vec::as_slice).unwrap_or(&[])
}

pub fn default_effort_for_model(cap: &AgentCapability, model: &str) -> Option<String> {
    let available = efforts_for_model(cap, model);
    cap.model_default_efforts.get(model).filter(|v| available.contains(v)).cloned()
        .or_else(|| available.iter().find(|v| v.as_str() == "medium").or(available.first()).cloned())
}

fn default_gemini_capability(note: Option<String>) -> AgentCapability {
    let efforts = vec![
        "low".to_string(),
        "medium".to_string(),
        "high".to_string(),
        "xhigh".to_string(),
        "max".to_string(),
    ];
    let models = vec![
        "gemini-4-neon".to_string(),
        "gemini-4-hydrogen".to_string(),
        "gemini-4-argon".to_string(),
        "gemini-3.8-flash".to_string(),
    ];
    AgentCapability {
        agent: AgentKind::Gemini,
        name: "Gemini".to_string(),
        models,
        efforts,
        model_efforts: HashMap::new(),
        model_default_efforts: HashMap::new(),
        model_context_windows: HashMap::new(),
        queried_live: false,
        note,
    }
}

fn default_deepseek_capability(note: Option<String>) -> AgentCapability {
    let efforts = vec![
        "none".to_string(),
        "low".to_string(),
        "high".to_string(),
        "max".to_string(),
    ];
    let models = vec![
        "deepseek-v4-pro".to_string(),
        "deepseek-flash".to_string(),
    ];
    let mut model_efforts = HashMap::new();
    for m in &models {
        model_efforts.insert(m.clone(), efforts.clone());
    }
    AgentCapability {
        agent: AgentKind::DeepSeek,
        name: "DeepSeek".to_string(),
        models,
        efforts,
        model_efforts,
        model_default_efforts: HashMap::new(),
        model_context_windows: HashMap::new(),
        queried_live: false,
        note,
    }
}

fn default_gpt_capability(note: Option<String>) -> AgentCapability {
    let model = crate::models::DEFAULT_GPT_MODEL.to_owned();
    let efforts: Vec<_> = crate::models::PROTOCOL_EFFORTS.iter().map(|s| s.to_string()).collect();
    AgentCapability {
        agent: AgentKind::Gpt,
        name: "GPT".to_string(),
        models: vec![model.clone()],
        model_efforts: HashMap::from([(model, efforts.clone())]),
        efforts,
        model_default_efforts: HashMap::new(),
        model_context_windows: HashMap::new(),
        queried_live: false,
        note,
    }
}

pub async fn query_all_capabilities(cfg: &AppConfig) -> Vec<AgentCapability> {
    query_all_capabilities_with_timeout(cfg, Duration::from_secs(25)).await
}

pub async fn query_all_capabilities_with_timeout(
    cfg: &AppConfig,
    timeout: Duration,
) -> Vec<AgentCapability> {
    let (gemini, gpt) = tokio::join!(
        query_gemini_capability_with_timeout(cfg, timeout),
        query_gpt_capability_with_timeout(timeout),
    );
    let deepseek = default_deepseek_capability(Some("DeepSeek 在线调用已停用".into()));
    if gemini.queried_live && gpt.queried_live {
        mark_live_refreshed();
    }
    vec![gemini, deepseek, gpt]
}

async fn kill_process_tree(pid: Option<u32>) {
    #[cfg(windows)]
    if let Some(pid) = pid {
        let mut tk = Command::new("taskkill.exe");
        tk.args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = tokio::time::timeout(Duration::from_secs(3), tk.status()).await;
    }
    #[cfg(not(windows))]
    let _ = pid;
}

async fn run_cli_capture(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
    include_stderr_on_success: bool,
) -> Result<String, String> {
    let mut cmd = if binary
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
    {
        let mut c = Command::new("cmd.exe");
        c.arg("/C").arg(binary);
        c
    } else {
        Command::new(binary)
    };
    cmd.args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let child = cmd.spawn().map_err(|e| format!("启动命令失败: {e}"))?;
    let pid = child.id();
    let mut fut = Box::pin(child.wait_with_output());
    let out = match tokio::time::timeout(timeout, &mut fut).await {
        Ok(res) => res.map_err(|e| format!("读取命令输出失败: {e}"))?,
        Err(_) => {
            kill_process_tree(pid).await;
            return Err("查询超时".to_string());
        }
    };

    if out.status.success() {
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        if include_stderr_on_success && !out.stderr.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&String::from_utf8_lossy(&out.stderr));
        }
        Ok(text)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr.chars().take(300).collect::<String>()
        } else {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !stdout.is_empty() {
                stdout.chars().take(300).collect::<String>()
            } else {
                format!("退出码 {:?}", out.status.code())
            }
        };
        Err(detail)
    }
}

fn query_error_note(provider: &str, raw: &str, status: Option<u16>, secrets: &[&str]) -> String {
    let lower = raw.to_lowercase();
    let reason = if status == Some(402) || ["quota exceeded", "quota exhausted", "resource_exhausted", "usage limit", "weekly limit", "额度耗尽", "余额不足"].iter().any(|s| lower.contains(s)) {
        "额度耗尽或余额不足"
    } else if status == Some(401) || ["not logged in", "not signed in", "unauthenticated", "login required", "sign in required", "authentication required", "invalid api key", "未登录"].iter().any(|s| lower.contains(s)) {
        if provider == "DeepSeek" { "API key 无效或认证失败" } else { "未登录或登录已失效" }
    } else if status == Some(429) {
        "请求限流或额度不足"
    } else if status == Some(403) {
        "访问被拒绝（权限或服务策略）"
    } else if status.is_some_and(|s| s >= 500) {
        "服务端错误"
    } else if ["网络", "timeout", "timed out", "超时", "dns", "tls", "certificate", "connection", "connect error", "dial tcp", "network", "failed to fetch"].iter().any(|s| lower.contains(s)) {
        "网络请求失败或超时"
    } else {
        "查询失败（原因未确定）"
    };
    let mut safe = raw.to_string();
    for secret in secrets.iter().filter(|s| !s.is_empty()) { safe = safe.replace(secret, "[已隐藏]"); }
    let sensitive = regex::Regex::new(r#"(?i)\bauthorization["']?\s*[:=]\s*["']?(?:(?:bearer|basic)\s+)?[^"'\s,;}]+|\bBearer\s+\S+|\bsk-[a-z0-9_-]+|\beyJ[a-z0-9_.-]+|(?:api[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|password|secret)["']?\s*[:=]\s*["']?[^"'\s,;}]+|://[^\s/@]+@"#).unwrap();
    safe = sensitive.replace_all(&safe, "[已隐藏]").into_owned();
    let summary = safe.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect::<String>();
    let http = status.map(|s| format!("HTTP {s}；")).unwrap_or_default();
    format!("未能查询到（{provider}：{reason}；{http}{}），显示默认值", if summary.is_empty() { "命令未提供错误详情" } else { &summary })
}

async fn query_gemini_capability_with_timeout(
    cfg: &AppConfig,
    timeout: Duration,
) -> AgentCapability {
    let Some(binary) = agent::resolve_cli_binary(AgentKind::Gemini) else {
        return default_gemini_capability(Some(
            "未能查询到（未找到 agy），显示默认值".to_string(),
        ));
    };

    let help_timeout = timeout.min(Duration::from_secs(8));
    let (models_res, help_res) = tokio::join!(
        run_cli_capture(&binary, &["models"], timeout, false),
        run_cli_capture(&binary, &["--help"], help_timeout, true),
    );

    let (parsed_models, mut parsed_model_efforts) = models_res
        .as_deref()
        .map(|raw| parse_agy_models_output(raw, cfg))
        .unwrap_or_default();
    let parsed_efforts = help_res
        .as_deref()
        .map(parse_agy_efforts_from_help)
        .unwrap_or_default();
    let protocol_help_efforts: Vec<String> = parsed_efforts
        .iter()
        .filter(|e| crate::models::PROTOCOL_EFFORTS.contains(&e.as_str()))
        .cloned()
        .collect();

    let mut cap = default_gemini_capability(None);
    let models_ok = !parsed_models.is_empty();

    if models_ok {
        // Fill protocol efforts from `agy --help` for suffix-less models like orchestrators.
        if !protocol_help_efforts.is_empty() {
            for model in &parsed_models {
                parsed_model_efforts
                    .entry(model.clone())
                    .or_insert_with(|| protocol_help_efforts.clone());
            }
        }
        cap.models = parsed_models;
        cap.model_efforts = parsed_model_efforts;
    }

    let mut effective_efforts = if !protocol_help_efforts.is_empty() {
        protocol_help_efforts
    } else {
        let mut union: Vec<String> = cap
            .model_efforts
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect();
        sort_efforts(&mut union);
        union
    };
    if !effective_efforts.is_empty() {
        sort_efforts(&mut effective_efforts);
        cap.efforts = effective_efforts;
    }
    let efforts_ok = !cap.efforts.is_empty() && !cap.model_efforts.is_empty();

    if models_ok && efforts_ok {
        cap.queried_live = true;
        cap.note = None;
    } else {
        cap.queried_live = false;
        let mut failures = Vec::new();
        if !models_ok {
            failures.push(format!(
                "agy models: {}",
                models_res.err().as_deref().unwrap_or("未返回可识别的模型")
            ));
        }
        if !efforts_ok {
            failures.push(format!(
                "agy --help: {}",
                help_res.err().as_deref().unwrap_or("未返回可识别的档位")
            ));
        }
        cap.note = Some(query_error_note("Gemini", &failures.join("; "), None, &[]));
    }
    cap
}

/// Parse `agy models` tab-separated output into deduplicated base model names and per-model effort levels.
pub fn parse_agy_models_output(raw: &str, cfg: &AppConfig) -> (Vec<String>, HashMap<String, Vec<String>>) {
    const EFFORT_SUFFIXES: &[(&str, &str)] = &[
        ("-xhigh", "xhigh"),
        ("-high", "high"),
        ("-medium", "medium"),
        ("-low", "low"),
        ("-max", "max"),
        ("-ultra", "ultra"),
    ];
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    let mut per_model: HashMap<String, Vec<String>> = HashMap::new();

    for line in raw.lines() {
        // A diagnostic can be tab-separated too. Reject it before dropping
        // an effort suffix, which might itself be part of a configured secret.
        let mut columns = line.split('\t');
        let id = columns.next().unwrap_or_default().trim();
        let Some(label) = columns.next().map(str::trim) else { continue };
        if !agy_model_id(id)
            || crate::mobile_access::tasks::clean(cfg, id) != id
        {
            continue;
        }
        let mut base = id;
        let mut matched_effort: Option<&str> = None;
        for &(suffix, eff) in EFFORT_SUFFIXES {
            if let Some(stripped) = base.strip_suffix(suffix) {
                if !stripped.is_empty() {
                    base = stripped;
                    matched_effort = Some(eff);
                    break;
                }
            }
        }
        if !agy_model_id(base) || !agy_model_label(id, base, label) { continue; }
        if seen.insert(base.to_string()) {
            models.push(base.to_string());
        }
        if let Some(eff) = matched_effort {
            per_model
                .entry(base.to_string())
                .or_default()
                .push(eff.to_string());
        }
    }

    for list in per_model.values_mut() {
        sort_efforts(list);
    }

    (models, per_model)
}

fn normalize_agy_slug(s: &str) -> String {
    s.split([' ', '-', '(', ')', '.'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

fn strip_agy_version_segment(slug: &str) -> Option<String> {
    let mut parts = slug.split('-');
    let family = parts.next()?;
    let rest: Vec<&str> = parts.collect();
    let first_non_digit = rest
        .iter()
        .position(|seg| !seg.bytes().all(|b| b.is_ascii_digit()))?;
    if first_non_digit == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(1 + rest.len() - first_non_digit);
    out.push(family);
    out.extend_from_slice(&rest[first_non_digit..]);
    Some(out.join("-"))
}

fn agy_model_label(id: &str, base: &str, label: &str) -> bool {
    if label == "model" {
        return true;
    }
    // "Gemini Neon (High)", "Gemini 4 Neon (High)", "Claude Opus 5.5 (Low)" and
    // "Orchestrator (Neon)/(Carbon)" are human-readable IDs. Diagnostics are rejected.
    let slug = normalize_agy_slug(label);
    if slug.is_empty() {
        return false;
    }
    let id_norm = normalize_agy_slug(id);
    let base_norm = normalize_agy_slug(base);
    if slug == id_norm
        || slug == base_norm
        || strip_agy_version_segment(&id_norm).as_deref() == Some(slug.as_str())
        || strip_agy_version_segment(&base_norm).as_deref() == Some(slug.as_str())
    {
        return true;
    }
    if base.starts_with("gemini-pro-orchestrator-")
        && base.strip_prefix("gemini-pro-") == Some(slug.as_str())
    {
        return true;
    }
    if base == "gemini-pro-orchestrator" {
        let trimmed = label.trim();
        if trimmed.eq_ignore_ascii_case("orchestrator") {
            return true;
        }
        if let Some(inner) = trimmed
            .strip_prefix("Orchestrator (")
            .and_then(|s| s.strip_suffix(')'))
        {
            let word = inner.trim();
            return !word.is_empty()
                && word.bytes().all(|b| b.is_ascii_alphanumeric())
                && !matches!(
                    word.to_ascii_lowercase().as_str(),
                    "error" | "warning" | "diagnostic" | "failed"
                );
        }
    }
    false
}

fn agy_model_id(id: &str) -> bool {
    if id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return false;
    }
    let Some((family, name)) = id.split_once('-') else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    let versioned = name.as_bytes().first().is_some_and(u8::is_ascii_digit);
    match family {
        "gemini" => {
            versioned
                || name == "pro-orchestrator"
                || name.starts_with("pro-orchestrator-")
                || name.split('-').next().is_some_and(|seg| {
                    matches!(
                        seg,
                        "pro"
                            | "flash"
                            | "ultra"
                            | "nano"
                            | "neon"
                            | "carbon"
                            | "helium"
                            | "hydrogen"
                            | "argon"
                    )
                })
        }
        "claude" => versioned || ["opus-", "sonnet-", "haiku-"].iter().any(|s| name.starts_with(s)),
        "gpt" => versioned || name.starts_with("oss-"),
        _ => false,
    }
}

// Configuration may have changed since the last successful capability query.
pub(crate) fn safe_agy_option(cfg: &AppConfig, model: &str) -> bool {
    agy_model_id(model) && crate::models::PROTOCOL_EFFORTS.iter().all(|level| {
        let original = format!("{model}-{level}");
        crate::mobile_access::tasks::clean(cfg, &original) == original
    })
}

/// Parse `--effort ... (low|medium|high|xhigh|max)` from `agy --help`.
pub fn parse_agy_efforts_from_help(help: &str) -> Vec<String> {
    for line in help.lines() {
        if line.contains("--effort") {
            if let (Some(l), Some(r)) = (line.rfind('('), line.rfind(')')) {
                if r > l + 1 {
                    let inside = &line[l + 1..r];
                    let mut levels: Vec<String> = inside
                        .split('|')
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect();
                    sort_efforts(&mut levels);
                    if !levels.is_empty() {
                        return levels;
                    }
                }
            }
        }
    }
    Vec::new()
}

#[derive(Debug, Deserialize)]
struct CodexModelsCache {
    #[serde(default)]
    models: Vec<CodexCacheModel>,
}

#[derive(Debug, Deserialize)]
struct CodexCacheModel {
    slug: String,
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    context_window: Option<usize>,
    #[serde(default)]
    supported_reasoning_levels: Vec<CodexReasoningLevel>,
}

#[derive(Debug, Deserialize)]
struct CodexReasoningLevel {
    effort: String,
}

pub fn parse_codex_model_list_pages(
    pages: &[Value],
) -> Option<(
    Vec<String>,
    Vec<String>,
    HashMap<String, Vec<String>>,
    HashMap<String, String>,
)> {
    let mut models = Vec::new();
    let mut seen_models = HashSet::new();
    let mut all_efforts = Vec::new();
    let mut per_model: HashMap<String, Vec<String>> = HashMap::new();
    let mut default_efforts: HashMap<String, String> = HashMap::new();

    for page in pages {
        let Some(entries) = page
            .get("data")
            .or_else(|| page.pointer("/result/data"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for entry in entries {
            if entry.get("hidden").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let slug = entry
                .get("model")
                .or_else(|| entry.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if slug.is_empty() {
                continue;
            }
            if seen_models.insert(slug.clone()) {
                models.push(slug.clone());
            }
            let mut m_effs = Vec::new();
            if let Some(levels) = entry
                .get("supportedReasoningEfforts")
                .and_then(Value::as_array)
            {
                for lvl in levels {
                    if let Some(raw) = lvl
                        .get("reasoningEffort")
                        .or_else(|| lvl.get("effort"))
                        .and_then(Value::as_str)
                    {
                        let e = raw.trim().to_ascii_lowercase();
                        if crate::models::PROTOCOL_EFFORTS.contains(&e.as_str()) {
                            m_effs.push(e.clone());
                            all_efforts.push(e);
                        }
                    }
                }
            }
            sort_efforts(&mut m_effs);
            if !m_effs.is_empty() {
                if let Some(def) = entry
                    .get("defaultReasoningEffort")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|e| m_effs.contains(e))
                {
                    default_efforts.insert(slug.clone(), def);
                }
                per_model.insert(slug, m_effs);
            }
        }
    }

    sort_efforts(&mut all_efforts);
    if models.is_empty() {
        return None;
    }
    if all_efforts.is_empty() {
        all_efforts = crate::models::PROTOCOL_EFFORTS
            .iter()
            .map(|s| s.to_string())
            .collect();
    }
    Some((models, all_efforts, per_model, default_efforts))
}

async fn query_codex_models_rpc(
    store: Option<&crate::codex_accounts::AccountStore>,
    account_name: Option<&str>,
    binary: &Path,
    home: &Path,
    timeout: Duration,
) -> Result<AgentCapability, String> {
    let is_batch = binary
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    let mut command = if is_batch {
        let mut c = Command::new("cmd.exe");
        c.arg("/C").arg(binary);
        c
    } else {
        Command::new(binary)
    };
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
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let mut child = match (store, account_name) {
        (Some(store), Some(name)) => {
            store.with_enabled(name, || command.spawn().map_err(|e| format!("无法启动 Codex 模型查询: {e}")))?
        }
        _ => command
            .spawn()
            .map_err(|e| format!("无法启动 Codex 模型查询: {e}"))?,
    };
    let pid = child.id();
    let stderr_task = child.stderr.take().map(|stderr| {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            let mut limited = stderr.take(4096);
            let _ = limited.read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).trim().to_string()
        })
    });

    let rpc_result = tokio::time::timeout(timeout, async {
        let mut stdin = child.stdin.take().ok_or("无法打开 Codex 查询输入")?;
        let mut lines = BufReader::new(child.stdout.take().ok_or("无法打开 Codex 查询输出")?).lines();
        stdin
            .write_all(
                format!(
                    "{}\n",
                    json!({
                        "id": 1,
                        "method": "initialize",
                        "params": {
                            "clientInfo": {
                                "name": "harness_models",
                                "version": env!("CARGO_PKG_VERSION")
                            }
                        }
                    })
                )
                .as_bytes(),
            )
            .await
            .map_err(|_| "Codex 模型查询初始化写入失败".to_string())?;

        let mut pages = Vec::new();
        let mut expected_id: i64 = 1;
        let mut page_count: usize = 0;

        while let Some(line) = lines
            .next_line()
            .await
            .map_err(|_| "读取 Codex 模型查询响应失败".to_string())?
        {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(msg_id) = v.get("id").and_then(Value::as_i64) else {
                continue;
            };
            if msg_id != expected_id {
                continue;
            }
            if let Some(err) = v.get("error") {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Codex 官方模型接口返回错误");
                return Err(msg.to_string());
            }
            if msg_id == 1 {
                if let (Some(store), Some(name)) = (store, account_name) {
                    store.with_enabled(name, || Ok(()))?;
                }
                expected_id = 2;
                stdin
                    .write_all(
                        b"{\"method\":\"initialized\"}\n{\"id\":2,\"method\":\"model/list\",\"params\":{\"limit\":100}}\n",
                    )
                    .await
                    .map_err(|_| "发送 Codex model/list 失败".to_string())?;
            } else {
                let result = v
                    .get("result")
                    .cloned()
                    .ok_or_else(|| "Codex model/list 未返回结果".to_string())?;
                let next_cursor = result
                    .get("nextCursor")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                pages.push(result);
                page_count += 1;
                if let (Some(cursor), true) = (next_cursor, page_count < 5) {
                    expected_id += 1;
                    let req = json!({
                        "id": expected_id,
                        "method": "model/list",
                        "params": { "limit": 100, "cursor": cursor }
                    });
                    stdin
                        .write_all(format!("{req}\n").as_bytes())
                        .await
                        .map_err(|_| "发送 Codex model/list 下一页失败".to_string())?;
                } else {
                    return Ok(pages);
                }
            }
        }
        Err("Codex 模型查询连接提前结束".to_string())
    })
    .await
    .unwrap_or_else(|_| Err("查询超时".to_string()));

    let _ = child.kill().await;
    if is_batch || rpc_result.is_err() {
        kill_process_tree(pid).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    let stderr_summary = match stderr_task {
        Some(handle) => tokio::time::timeout(Duration::from_millis(400), handle)
            .await
            .ok()
            .and_then(|res| res.ok())
            .filter(|s| !s.is_empty()),
        None => None,
    };

    let pages = rpc_result.map_err(|err| {
        if let Some(stderr) = stderr_summary.filter(|s| !err.contains(s.as_str())) {
            format!("{err} ({stderr})")
        } else {
            err
        }
    })?;
    let (models, efforts, model_efforts, model_default_efforts) =
        parse_codex_model_list_pages(&pages)
            .ok_or_else(|| "Codex model/list 未返回可用模型".to_string())?;

    // Optional read-only enrichment for context windows from the account's cache file.
    let model_context_windows = fs::read_to_string(home.join("models_cache.json"))
        .ok()
        .and_then(|raw| parse_codex_models_cache_with_context(&raw))
        .map(|(_, _, _, cw)| cw)
        .unwrap_or_default();

    Ok(AgentCapability {
        agent: AgentKind::Gpt,
        name: "GPT".to_string(),
        models,
        efforts,
        model_efforts,
        model_default_efforts,
        model_context_windows,
        queried_live: true,
        note: None,
    })
}

async fn query_gpt_capability_with_timeout(timeout: Duration) -> AgentCapability {
    let store = crate::codex_accounts::AccountStore::current();
    match store.model_query_homes() {
        Ok((true, homes)) => {
            if homes.is_empty() {
                return default_gpt_capability(Some(
                    "未能查询到（GPT：Codex 账号池中没有已启用且已登录的账号），显示默认值"
                        .to_string(),
                ));
            }
            let Some(binary) = agent::resolve_cli_binary(AgentKind::Gpt) else {
                return default_gpt_capability(Some(
                    "未能查询到（未找到 codex），显示默认值".to_string(),
                ));
            };
            let deadline = Instant::now() + timeout;
            let mut last_err = "Codex 官方模型查询失败".to_string();
            let candidates: Vec<_> = homes.into_iter().take(2).collect();
            let total_candidates = candidates.len();
            for (idx, (name, home)) in candidates.into_iter().enumerate() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining < Duration::from_secs(1) {
                    last_err = "查询超时".to_string();
                    break;
                }
                let attempt_timeout =
                    per_account_query_timeout(remaining, total_candidates.saturating_sub(idx));
                match query_codex_models_rpc(
                    Some(&store),
                    Some(&name),
                    &binary,
                    &home,
                    attempt_timeout,
                )
                .await
                {
                    Ok(cap) => return cap,
                    Err(err) => last_err = err,
                }
            }
            return default_gpt_capability(Some(query_error_note("GPT", &last_err, None, &[])));
        }
        Ok((false, _)) => {
            if let Some(dir) = std::env::var("CODEX_HOME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .filter(|dir| !crate::codex_accounts::is_main_codex_home(dir))
            {
                if let Some(binary) = agent::resolve_cli_binary(AgentKind::Gpt) {
                    match query_codex_models_rpc(None, None, &binary, &dir, timeout).await {
                        Ok(cap) => return cap,
                        Err(err) => {
                            return default_gpt_capability(Some(query_error_note(
                                "GPT", &err, None, &[],
                            )));
                        }
                    }
                }
            }
            return default_gpt_capability(Some(
                "未能查询到（GPT：未配置 Codex 账号池，请先在设置中添加并登录 Codex 账号），显示默认值"
                    .to_string(),
            ));
        }
        Err(err) => {
            return default_gpt_capability(Some(query_error_note("GPT", &err, None, &[])));
        }
    }
}

pub fn parse_codex_models_cache(
    raw: &str,
) -> Option<(Vec<String>, Vec<String>, HashMap<String, Vec<String>>)> {
    let (models, efforts, per_model, _) = parse_codex_models_cache_with_context(raw)?;
    Some((models, efforts, per_model))
}

pub fn parse_codex_models_cache_with_context(
    raw: &str,
) -> Option<(
    Vec<String>,
    Vec<String>,
    HashMap<String, Vec<String>>,
    HashMap<String, usize>,
)> {
    let parsed: CodexModelsCache = serde_json::from_str(raw).ok()?;
    let mut models = Vec::new();
    let mut seen_models = HashSet::new();
    let mut all_efforts = Vec::new();
    let mut per_model: HashMap<String, Vec<String>> = HashMap::new();
    let mut context_windows: HashMap<String, usize> = HashMap::new();

    for m in parsed.models {
        if m.visibility
            .as_deref()
            .map(|v| v.eq_ignore_ascii_case("hide"))
            .unwrap_or(false)
        {
            continue;
        }
        let slug = m.slug.trim().to_string();
        if slug.is_empty() {
            continue;
        }
        if seen_models.insert(slug.clone()) {
            models.push(slug.clone());
        }
        if let Some(cw) = m.context_window {
            if cw > 0 {
                context_windows.insert(slug.clone(), cw);
            }
        }
        let mut m_effs = Vec::new();
        for lvl in m.supported_reasoning_levels {
            let e = lvl.effort.trim().to_ascii_lowercase();
            if crate::models::PROTOCOL_EFFORTS.contains(&e.as_str()) {
                m_effs.push(e.clone());
                all_efforts.push(e);
            }
        }
        sort_efforts(&mut m_effs);
        if !m_effs.is_empty() {
            per_model.insert(slug, m_effs);
        }
    }

    sort_efforts(&mut all_efforts);
    if models.is_empty() {
        return None;
    }
    if all_efforts.is_empty() {
        all_efforts = crate::models::PROTOCOL_EFFORTS.iter().map(|s| s.to_string()).collect();
    }
    Some((models, all_efforts, per_model, context_windows))
}

#[derive(Debug, Deserialize)]
struct DeepSeekModelsResp {
    #[serde(default)]
    data: Vec<DeepSeekModelEntry>,
}

#[derive(Debug, Deserialize)]
struct DeepSeekModelEntry {
    id: String,
    #[serde(default)]
    effort: Option<DeepSeekEffortMeta>,
}

#[derive(Debug, Deserialize)]
struct DeepSeekEffortMeta {
    #[serde(default)]
    supported_levels: Vec<String>,
}

/// Parse DeepSeek `/models` JSON. Includes `none` (disable thinking) + supported levels (`low`, `high`, `max`).
pub fn parse_deepseek_models_json(
    raw: &str,
) -> Option<(Vec<String>, Vec<String>, HashMap<String, Vec<String>>)> {
    let parsed: DeepSeekModelsResp = serde_json::from_str(raw).ok()?;
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    let mut all_efforts = vec!["none".to_string()];
    let mut per_model: HashMap<String, Vec<String>> = HashMap::new();

    for entry in parsed.data {
        let id = entry.id.trim().to_string();
        if id.is_empty() {
            continue;
        }
        if seen.insert(id.clone()) {
            models.push(id.clone());
        }
        let mut m_effs = vec!["none".to_string()];
        if let Some(meta) = entry.effort {
            for lvl in meta.supported_levels {
                let norm = lvl.trim().to_ascii_lowercase();
                if !norm.is_empty() {
                    m_effs.push(norm.clone());
                    all_efforts.push(norm);
                }
            }
        }
        if m_effs.len() == 1 {
            m_effs.extend(["low".to_string(), "high".to_string(), "max".to_string()]);
            all_efforts.extend(["low".to_string(), "high".to_string(), "max".to_string()]);
        }
        sort_efforts(&mut m_effs);
        per_model.insert(id, m_effs);
    }

    if models.is_empty() {
        return None;
    }
    sort_efforts(&mut all_efforts);
    Some((models, all_efforts, per_model))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_query_errors_distinguish_causes_and_redact_secrets() {
        for (raw, expected) in [("weekly limit reached", "额度耗尽"), ("not logged in", "未登录"), ("dial tcp: connection reset", "网络请求失败"), ("unexpected response", "原因未确定"), ("查询超时", "超时")] {
            let note = query_error_note("Gemini", raw, None, &[]);
            assert!(note.contains(expected), "{note}");
            assert!(note.contains(raw));
        }
        for (status, expected) in [(401, "认证失败"), (402, "余额不足"), (403, "访问被拒绝"), (429, "请求限流"), (503, "服务端错误")] {
            let note = query_error_note("DeepSeek", "upstream error", Some(status), &[]);
            assert!(note.contains(expected), "{note}");
            assert!(note.contains(&format!("HTTP {status}")));
        }
        let raw = r#"key=opaque-fixture-key Authorization: Bearer fixture-token {"access_token":"fixture-access","refresh_token":"fixture-refresh"} sk-fixture-secret eyJfixture.jwt.signature"#;
        let note = query_error_note("DeepSeek", raw, Some(401), &["opaque-fixture-key"]);
        for secret in ["opaque-fixture-key", "fixture-token", "fixture-access", "fixture-refresh", "sk-fixture-secret", "eyJfixture"] { assert!(!note.contains(secret), "secret was not redacted"); }
        assert!(query_error_note("Gemini", &"错".repeat(500), None, &[]).chars().count() < 310);
    }

    #[test]
    fn parse_agy_models_and_efforts() {
        let sample = "Fetching available models...\n\
gemini-4-neon-high\tGemini 4 Neon (High)\n\
gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)\n\
gemini-4-hydrogen-low\tGemini 4 Hydrogen (Low)\n\
gemini-pro-orchestrator-neon\tOrchestrator (Neon)\n";
        let (models, per_model) = parse_agy_models_output(sample, &AppConfig::default());
        assert_eq!(
            models,
            vec![
                "gemini-4-neon".to_string(),
                "gemini-4-hydrogen".to_string(),
                "gemini-pro-orchestrator-neon".to_string()
            ]
        );
        assert_eq!(
            per_model.get("gemini-4-neon").unwrap(),
            &vec!["high".to_string(), "xhigh".to_string()]
        );

        let help =
            "  --effort  Reasoning effort for the current CLI session (low|medium|high|xhigh|max)\n";
        let efforts = parse_agy_efforts_from_help(help);
        assert_eq!(efforts, vec!["low", "medium", "high", "xhigh", "max"]);
    }

    #[test]
    fn parse_real_agy_models_output_without_dropping_valid_models() {
        let sample = "Fetching available models...\n\
gemini-4-neon-high\tGemini Neon (High)\n\
gemini-4-neon-xhigh\tGemini Neon (XHigh)\n\
gemini-4-neon-medium\tGemini Neon (Medium)\n\
gemini-4-neon-low\tGemini Neon (Low)\n\
gemini-4-carbon-medium\tGemini Carbon (Medium)\n\
gemini-4-carbon-high\tGemini Carbon (High)\n\
gemini-4-carbon-low\tGemini Carbon (Low)\n\
gemini-helium-high\tGemini Helium (High)\n\
gemini-helium-xhigh\tGemini Helium (XHigh)\n\
gemini-helium-medium\tGemini Helium (Medium)\n\
gemini-helium-low\tGemini Helium (Low)\n\
gemini-4-hydrogen-high\tGemini Hydrogen (High)\n\
gemini-4-hydrogen-xhigh\tGemini Hydrogen (XHigh)\n\
gemini-4-hydrogen-medium\tGemini Hydrogen (Medium)\n\
gemini-4-hydrogen-low\tGemini Hydrogen (Low)\n\
gemini-pro-orchestrator-neon\tOrchestrator (Neon)\n\
gemini-pro-orchestrator\tOrchestrator (Carbon)\n\
claude-opus-5-5-low\tClaude Opus 5.5 (Low)\n\
claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)\n\
claude-opus-5-5-high\tClaude Opus 5.5 (High)\n\
claude-sonnet-5-5-low\tClaude Sonnet 5.5 (Low)\n\
claude-sonnet-5-5-medium\tClaude Sonnet 5.5 (Medium)\n\
claude-sonnet-5-5-high\tClaude Sonnet 5.5 (High)\n\
gemini-pro-orchestrator\tOrchestrator (error)\n";
        let (models, per_model) = parse_agy_models_output(sample, &AppConfig::default());
        assert_eq!(
            models,
            vec![
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-helium",
                "gemini-4-hydrogen",
                "gemini-pro-orchestrator-neon",
                "gemini-pro-orchestrator",
                "claude-opus-5-5",
                "claude-sonnet-5-5",
            ]
        );
        assert_eq!(
            per_model.get("gemini-4-neon").unwrap(),
            &vec!["low", "medium", "high", "xhigh"]
        );
        assert_eq!(
            per_model.get("gemini-4-carbon").unwrap(),
            &vec!["low", "medium", "high"]
        );
        assert_eq!(
            per_model.get("gemini-helium").unwrap(),
            &vec!["low", "medium", "high", "xhigh"]
        );
        assert_eq!(
            per_model.get("claude-opus-5-5").unwrap(),
            &vec!["low", "medium", "high"]
        );
        assert!(safe_agy_option(&AppConfig::default(), "gemini-helium"));
        assert!(safe_agy_option(&AppConfig::default(), "gemini-pro-orchestrator"));
    }

    #[test]
    fn parse_codex_live_model_list_filters_hidden_and_unsupported_efforts() {
        let pages = vec![json!({
            "data": [
                {
                    "id": "gpt-6.3-astra",
                    "model": "gpt-6.3-astra",
                    "hidden": false,
                    "defaultReasoningEffort": "low",
                    "supportedReasoningEfforts": [
                        {"reasoningEffort": "low"},
                        {"reasoningEffort": "medium"},
                        {"reasoningEffort": "high"},
                        {"reasoningEffort": "xhigh"},
                        {"reasoningEffort": "max"},
                        {"reasoningEffort": "ultra"},
                        {"reasoningEffort": "persistent"}
                    ]
                },
                {
                    "id": "gpt-hidden",
                    "model": "gpt-hidden",
                    "hidden": true,
                    "defaultReasoningEffort": "medium",
                    "supportedReasoningEfforts": [{"reasoningEffort": "medium"}]
                },
                {
                    "id": "gpt-6-luna",
                    "model": "gpt-6-luna",
                    "hidden": false,
                    "defaultReasoningEffort": "medium",
                    "supportedReasoningEfforts": [
                        {"reasoningEffort": "max"},
                        {"reasoningEffort": "low"},
                        {"reasoningEffort": "medium"},
                        {"reasoningEffort": "high"}
                    ]
                }
            ]
        })];
        let (models, efforts, per_model, defaults) =
            parse_codex_model_list_pages(&pages).unwrap();
        assert_eq!(models, vec!["gpt-6.3-astra", "gpt-6-luna"]);
        assert_eq!(efforts, vec!["low", "medium", "high", "xhigh", "max", "ultra"]);
        assert_eq!(
            per_model.get("gpt-6.3-astra").unwrap(),
            &vec!["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        assert_eq!(per_model.get("gpt-6-luna").unwrap(), &vec!["low", "medium", "high", "max"]);
        assert_eq!(defaults.get("gpt-6.3-astra").map(String::as_str), Some("low"));
        assert_eq!(defaults.get("gpt-6-luna").map(String::as_str), Some("medium"));
    }

    #[tokio::test]
    #[ignore = "queries live agy models and codex app-server model/list using configured pool"]
    async fn query_all_capabilities_live_smoke() {
        let caps = query_all_capabilities(&AppConfig::default()).await;
        for cap in &caps {
            println!(
                "{}: live={} models={:?} note={:?}",
                cap.name, cap.queried_live, cap.models, cap.note
            );
            for m in &cap.models {
                println!("  {} -> {:?}", m, cap.model_efforts.get(m));
            }
        }
        let gpt = caps.iter().find(|c| c.agent == AgentKind::Gpt).unwrap();
        let gemini = caps.iter().find(|c| c.agent == AgentKind::Gemini).unwrap();
        assert!(gpt.queried_live, "GPT live query failed: {:?}", gpt.note);
        assert!(!gpt.models.is_empty());
        assert!(gpt.models.iter().all(|m| gpt.model_efforts.get(m).is_some_and(|e| !e.is_empty())));
        assert!(gemini.queried_live, "Gemini live query failed: {:?}", gemini.note);
        assert!(!gemini.models.is_empty());
        assert!(gemini.models.iter().all(|m| gemini.model_efforts.get(m).is_some_and(|e| !e.is_empty())));
    }

    #[test]
    fn parse_codex_cache_filters_hidden_and_sorts_efforts() {
        let sample = r#"{
          "models": [
            {
              "slug": "gpt-6.3-astra",
              "visibility": "list",
              "context_window": 500000,
              "supported_reasoning_levels": [{"effort": "ultra"}, {"effort": "low"}, {"effort": "high"}, {"effort": "unknown"}]
            },
            {
              "slug": "gpt-reserve",
              "visibility": "hide",
              "context_window": 272000,
              "supported_reasoning_levels": [{"effort": "medium"}]
            }
          ]
        }"#;
        let (models, efforts, per_model, ctx_windows) =
            parse_codex_models_cache_with_context(sample).unwrap();
        assert_eq!(models, vec!["gpt-6.3-astra"]);
        assert_eq!(efforts, vec!["low", "high", "ultra"]);
        assert_eq!(
            per_model.get("gpt-6.3-astra").unwrap(),
            &vec!["low".to_string(), "high".to_string(), "ultra".to_string()]
        );
        assert_eq!(ctx_windows.get("gpt-6.3-astra"), Some(&500_000));
        assert!(!ctx_windows.contains_key("gpt-reserve"));
    }

    #[test]
    fn per_account_timeout_reserves_budget_for_second_candidate_and_cooldown_tracks_live_success() {
        assert_eq!(
            per_account_query_timeout(Duration::from_secs(25), 2),
            Duration::from_secs(12)
        );
        assert_eq!(
            per_account_query_timeout(Duration::from_secs(9), 2),
            Duration::from_secs(9)
        );
        assert_eq!(
            per_account_query_timeout(Duration::from_secs(13), 1),
            Duration::from_secs(13)
        );
        reset_live_refresh_for_test();
        assert!(!recently_refreshed(Duration::from_secs(3)));
        mark_live_refreshed();
        assert!(recently_refreshed(Duration::from_secs(3)));
        reset_live_refresh_for_test();
    }

    #[test]
    fn parse_deepseek_models_list_with_efforts() {
        let sample = r#"{"object":"list","data":[
          {"id":"deepseek-flash","effort":{"supported_levels":["low","high","max"]}},
          {"id":"deepseek-v4-pro","effort":{"supported_levels":["low","high","max"]}}
        ]}"#;
        let (models, efforts, per_model) = parse_deepseek_models_json(sample).unwrap();
        assert_eq!(models, vec!["deepseek-flash", "deepseek-v4-pro"]);
        assert_eq!(efforts, vec!["none", "low", "high", "max"]);
        assert_eq!(
            per_model.get("deepseek-v4-pro").unwrap(),
            &vec!["none".to_string(), "low".to_string(), "high".to_string(), "max".to_string()]
        );
    }
}
