use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;

use crate::agent;
use crate::models::{AgentCapability, AgentKind, AppConfig};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const DEEPSEEK_MODELS_URL: &str = "https://api.deepseek.com/models";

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

fn parse_codex_default_efforts(raw: &str) -> HashMap<String, String> {
    let Ok(cache) = serde_json::from_str::<CodexModelsCache>(raw) else { return HashMap::new(); };
    cache.models.into_iter().filter_map(|m| m.default_reasoning_level.map(|effort| (m.slug, effort))).collect()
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

/// Query all three agents concurrently for their live models and supported reasoning effort levels.
pub async fn query_all_capabilities(cfg: &AppConfig) -> Vec<AgentCapability> {
    let (gemini, deepseek, gpt) = tokio::join!(
        query_gemini_capability(cfg),
        query_deepseek_capability(cfg.deepseek_api_key.trim().to_string()),
        query_gpt_capability()
    );
    vec![gemini, deepseek, gpt]
}

async fn run_cli_capture(
    binary: &PathBuf,
    args: &[&str],
    timeout_secs: u64,
) -> Result<String, String> {
    let mut cmd = Command::new(binary);
    cmd.args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let fut = cmd.output();
    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
        .await
        .map_err(|_| "查询超时".to_string())?
        .map_err(|e| format!("启动命令失败: {e}"))?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("退出码 {:?}", out.status.code()))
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

fn error_chain(error: &dyn std::error::Error) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(e) = source {
        parts.push(e.to_string());
        source = e.source();
        if parts.len() >= 6 { break; }
    }
    parts.join(": ")
}

async fn query_gemini_capability(cfg: &AppConfig) -> AgentCapability {
    let Some(binary) = agent::resolve_cli_binary(AgentKind::Gemini) else {
        return default_gemini_capability(Some(
            "未能查询到（未找到 agy），显示默认值".to_string(),
        ));
    };

    let (models_res, help_res) = tokio::join!(
        run_cli_capture(&binary, &["models"], 15),
        run_cli_capture(&binary, &["--help"], 8),
    );

    let (parsed_models, parsed_model_efforts) = models_res
        .as_deref()
        .map(|raw| parse_agy_models_output(raw, cfg))
        .unwrap_or_default();
    let parsed_efforts = help_res
        .as_deref()
        .map(parse_agy_efforts_from_help)
        .unwrap_or_default();

    let mut cap = default_gemini_capability(None);
    let models_ok = !parsed_models.is_empty();
    let efforts_ok = !parsed_efforts.is_empty();

    if models_ok {
        cap.models = parsed_models;
        cap.model_efforts = parsed_model_efforts;
    }
    if efforts_ok {
        cap.efforts = parsed_efforts;
    }

    if models_ok && efforts_ok {
        cap.queried_live = true;
        cap.note = None;
    } else {
        cap.queried_live = false;
        let mut failures = Vec::new();
        if !models_ok {
            failures.push(format!("agy models: {}", models_res.err().as_deref().unwrap_or("未返回可识别的模型")));
        }
        if !efforts_ok {
            failures.push(format!("agy --help: {}", help_res.err().as_deref().unwrap_or("未返回可识别的档位")));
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

fn agy_model_label(id: &str, base: &str, label: &str) -> bool {
    if label == "model" { return true; }
    // "Gemini 4 Neon (High)" and "Orchestrator (Neon)" are human-readable IDs.
    // A diagnostic beginning with just the provider and version is not a match.
    let slug = label.split([' ', '-', '(', ')']).filter(|s| !s.is_empty())
        .collect::<Vec<_>>().join("-").to_ascii_lowercase();
    slug == id || slug == base || (base.starts_with("gemini-pro-orchestrator-")
        && base.strip_prefix("gemini-pro-") == Some(slug.as_str()))
}

fn agy_model_id(id: &str) -> bool {
    if id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return false;
    }
    let Some((family, name)) = id.split_once('-') else { return false };
    let versioned = name.as_bytes().first().is_some_and(u8::is_ascii_digit);
    match family {
        "gemini" => versioned || name.starts_with("pro-orchestrator-"),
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
    default_reasoning_level: Option<String>,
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

async fn query_gpt_capability() -> AgentCapability {
    tokio::task::spawn_blocking(query_gpt_capability_sync)
        .await
        .unwrap_or_else(|_| default_gpt_capability(Some("未能查询到，显示默认值".to_string())))
}

fn query_gpt_capability_sync() -> AgentCapability {
    let codex_home = std::env::var("CODEX_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .map(|p| PathBuf::from(p).join(".codex"))
        });

    if let Some(dir) = codex_home {
        let cache_path = dir.join("models_cache.json");
        if let Ok(content) = fs::read_to_string(&cache_path) {
            if let Some((models, efforts, model_efforts, model_context_windows)) =
                parse_codex_models_cache_with_context(&content)
            {
                return AgentCapability {
                    agent: AgentKind::Gpt,
                    name: "GPT".to_string(),
                    models,
                    efforts,
                    model_efforts,
                    model_default_efforts: parse_codex_default_efforts(&content),
                    model_context_windows,
                    queried_live: true,
                    note: None,
                };
            }
        }
    }

    default_gpt_capability(Some(
        "未能查询到（未读取到 codex 模型缓存），显示默认值".to_string(),
    ))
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

async fn query_deepseek_capability(api_key: String) -> AgentCapability {
    if api_key.trim().is_empty() {
        return default_deepseek_capability(Some(
            "未能查询到（未配置 DeepSeek API key），显示默认值".to_string(),
        ));
    }

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return default_deepseek_capability(Some(query_error_note("DeepSeek", &format!("网络初始化失败: {}", error_chain(&e)), None, &[api_key.trim()])))
        }
    };

    let resp = match client
        .get(DEEPSEEK_MODELS_URL)
        .bearer_auth(api_key.trim())
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return default_deepseek_capability(Some(query_error_note("DeepSeek", &format!("网络请求失败: {}", error_chain(&e)), None, &[api_key.trim()])))
        }
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let raw = resp.text().await.unwrap_or_else(|e| format!("读取错误响应失败: {}", error_chain(&e)));
        return default_deepseek_capability(Some(query_error_note("DeepSeek", &raw, Some(status), &[api_key.trim()])));
    }

    let body = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            return default_deepseek_capability(Some(query_error_note("DeepSeek", &format!("读取响应失败: {}", error_chain(&e)), None, &[api_key.trim()])))
        }
    };

    match parse_deepseek_models_json(&body) {
        Some((models, efforts, model_efforts)) => AgentCapability {
            agent: AgentKind::DeepSeek,
            name: "DeepSeek".to_string(),
            models,
            efforts,
            model_efforts,
            model_default_efforts: HashMap::new(),
            model_context_windows: HashMap::new(),
            queried_live: true,
            note: None,
        },
        None => default_deepseek_capability(Some(query_error_note("DeepSeek", &format!("响应解析失败: {body}"), None, &[api_key.trim()]))),
    }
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
