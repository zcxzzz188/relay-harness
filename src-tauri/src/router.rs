use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use serde::{Deserialize, Serialize};

use crate::capabilities;
use crate::config;
use crate::models::{
    default_llm_parser_fallback_enabled, default_watchdog_enabled, AgentKind, AgentModelSelection,
    AgentCapability, EffortLevel, SemanticRouterConfig,
};

const EMBEDDED_ROLES_JSON: &str = include_str!("../../agent-roles.json");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRoleEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_defaults: Option<crate::models::RoleDefaults>,
    pub name: String,
    pub cli: String,
    pub roles: Vec<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
    #[serde(default)]
    pub available_efforts: Vec<String>,
    pub cost: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingRule {
    pub keywords: Vec<String>,
    pub agent: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RolesConfig {
    pub agents: Vec<AgentRoleEntry>,
    pub routing: Vec<RoutingRule>,
    pub default_agent: String,
    #[serde(default)]
    pub fallback: HashMap<String, String>,
    #[serde(default)]
    pub semantic_router: SemanticRouterConfig,
    #[serde(default = "default_watchdog_enabled")]
    pub watchdog_enabled: bool,
    #[serde(default = "default_llm_parser_fallback_enabled")]
    pub llm_parser_fallback_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDecision {
    pub agent: AgentKind,
    pub model: Option<String>,
    pub effective_effort: Option<String>,
    pub auto_routed: bool,
}

static ROLES_CONFIG: OnceLock<RwLock<RolesConfig>> = OnceLock::new();

/// Resolve the single source-of-truth path for `agent-roles.json`.
pub fn resolve_roles_json_path() -> PathBuf {
    let mut search_roots: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        search_roots.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            search_roots.push(dir.to_path_buf());
        }
    }

    for root in search_roots {
        let mut cur: Option<&Path> = Some(root.as_path());
        for _ in 0..5 {
            if let Some(dir) = cur {
                let candidate = dir.join("agent-roles.json");
                if candidate.is_file() {
                    return candidate;
                }
                cur = dir.parent();
            } else {
                break;
            }
        }
    }

    let fallback = config::resolve_data_dir().join("agent-roles.json");
    if !fallback.exists() {
        if let Some(parent) = fallback.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&fallback, EMBEDDED_ROLES_JSON);
    }
    fallback
}

fn load_roles_config_from_disk() -> RolesConfig {
    let path = resolve_roles_json_path();
    if let Ok(content) = fs::read_to_string(&path) {
        if let Ok(parsed) = serde_json::from_str::<RolesConfig>(&content) {
            if parsed.agents.iter().all(|a| !a.model.trim().is_empty()) {
                return parsed;
            }
        }
    }
    serde_json::from_str::<RolesConfig>(EMBEDDED_ROLES_JSON)
        .expect("embedded agent-roles.json must be valid JSON")
}

fn roles_lock() -> &'static RwLock<RolesConfig> {
    ROLES_CONFIG.get_or_init(|| RwLock::new(load_roles_config_from_disk()))
}

pub fn get_roles_config() -> RolesConfig {
    roles_lock().read().unwrap().clone()
}

// Consume the switch transition once, under the settings write lock. A later
// poll must not clear a new quota error from chat or Watchdog.
pub(crate) fn replace_roles(current: &mut RolesConfig, next: &RolesConfig) {
    if (!current.llm_parser_fallback_enabled && next.llm_parser_fallback_enabled)
        || (!current.semantic_router.enabled && next.semantic_router.enabled)
        || (!current.watchdog_enabled && next.watchdog_enabled)
    {
        crate::semantic_router::resume_semantics();
    }
    current.clone_from(next);
}

pub fn reload_roles_config() -> RolesConfig {
    let mut guard = roles_lock().write().unwrap();
    let fresh = load_roles_config_from_disk();
    replace_roles(&mut guard, &fresh);
    fresh
}

pub(crate) const SETTINGS_CONFLICT: &str = "模型设置已变化，请重新加载后确认";

pub(crate) fn settings_revision(cfg: &RolesConfig) -> String {
    use sha2::{Digest, Sha256};
    let fields = (&cfg.agents, &cfg.semantic_router, cfg.watchdog_enabled, cfg.llm_parser_fallback_enabled);
    format!("{:x}", Sha256::digest(serde_json::to_vec(&fields).unwrap()))
}

/// Read current per-agent `{ model, effort, available_efforts }` directly from `agent-roles.json`.
pub fn get_model_selections() -> HashMap<String, AgentModelSelection> {
    selections(reload_roles_config())
}

pub(crate) fn selections(cfg: RolesConfig) -> HashMap<String, AgentModelSelection> {
    let mut out = HashMap::new();
    for entry in cfg.agents {
        out.insert(
            entry.name,
            AgentModelSelection {
                role_defaults: entry.role_defaults,
                model: entry.model,
                effort: entry.effort,
                available_efforts: entry.available_efforts,
            },
        );
    }
    out
}

/// Read current semantic router configuration directly from `agent-roles.json`.
pub fn get_semantic_router_config() -> SemanticRouterConfig {
    let cfg = get_roles_config();
    normalize_semantic_router_config(&cfg.semantic_router)
}

/// Read current watchdog enabled toggle from `agent-roles.json` (defaults to `true`).
pub fn get_watchdog_enabled() -> bool {
    get_roles_config().watchdog_enabled
}

/// Read the opt-in mail semantic switch from `agent-roles.json`.
pub fn get_llm_parser_fallback_enabled() -> bool {
    get_roles_config().llm_parser_fallback_enabled
}

pub(crate) fn normalize_semantic_router_config(raw: &SemanticRouterConfig) -> SemanticRouterConfig {
    let agent = match raw.agent.trim().to_ascii_lowercase().as_str() {
        "gemini" | "agy" => "Gemini".to_string(),
        "gpt" | "codex" => "GPT".to_string(),
        _ => "DeepSeek".to_string(),
    };
    let model = if raw.model.trim().is_empty() {
        match agent.as_str() {
            "Gemini" => "gemini-3.8-flash".to_string(),
            "GPT" => crate::models::DEFAULT_GPT_MODEL.to_string(),
            _ => "deepseek-flash".to_string(),
        }
    } else {
        raw.model.trim().to_string()
    };
    SemanticRouterConfig {
        enabled: raw.enabled,
        agent,
        model,
    }
}

/// Persist updated per-agent `{ model, effort, available_efforts }` and optional semantic router / watchdog config back to `agent-roles.json` and hot-reload.
pub fn save_model_selections(
    selections: &HashMap<String, AgentModelSelection>,
) -> Result<RolesConfig, String> {
    save_model_and_router_settings(selections, None, None, None, &settings_revision(&reload_roles_config()))
}

pub fn save_model_and_router_settings(
    selections: &HashMap<String, AgentModelSelection>,
    semantic_router: Option<&SemanticRouterConfig>,
    watchdog_enabled: Option<bool>,
    llm_parser_fallback_enabled: Option<bool>,
    expected: &str,
) -> Result<RolesConfig, String> {
    let mut guard = roles_lock().write().map_err(|_| "模型设置暂不可用")?;
    let path = resolve_roles_json_path();
    let updated = checked_save(&path, expected, selections, semantic_router, watchdog_enabled, llm_parser_fallback_enabled)?;
    replace_roles(&mut guard, &updated);
    Ok(updated)
}

pub(crate) fn checked_save(
    path: &Path, expected: &str, selections: &HashMap<String, AgentModelSelection>,
    semantic_router: Option<&SemanticRouterConfig>, watchdog: Option<bool>, fallback: Option<bool>,
) -> Result<RolesConfig, String> {
    let current: RolesConfig = serde_json::from_slice(&fs::read(path).map_err(|_| "模型配置读取失败")?)
        .map_err(|_| "模型配置不可解析，请回桌面核实")?;
    if expected != settings_revision(&current) {
        return Err(SETTINGS_CONFLICT.into());
    }
    if selections.keys().any(|key| current.agents.iter().filter(|a| &a.name == key).count() != 1) {
        return Err("模型配置缺失或重复".into());
    }
    write_selections(path, current, selections, semantic_router, watchdog, fallback)
}

pub fn save_model_selections_to(
    path: &Path,
    selections: &HashMap<String, AgentModelSelection>,
    semantic_router: Option<&SemanticRouterConfig>,
    watchdog_enabled: Option<bool>,
    llm_parser_fallback_enabled: Option<bool>,
) -> Result<(), String> {
    let current = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "模型配置不可解析")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::from_str(EMBEDDED_ROLES_JSON).unwrap(),
        Err(_) => return Err("模型配置读取失败".into()),
    };
    write_selections(path, current, selections, semantic_router, watchdog_enabled, llm_parser_fallback_enabled).map(drop)
}

fn write_selections(
    path: &Path, mut cfg: RolesConfig, selections: &HashMap<String, AgentModelSelection>,
    semantic_router: Option<&SemanticRouterConfig>, watchdog_enabled: Option<bool>,
    llm_parser_fallback_enabled: Option<bool>,
) -> Result<RolesConfig, String> {
    for (agent_name, sel) in selections {
        if sel.model.trim().is_empty() {
            return Err(format!("{agent_name} 的模型名不能为空"));
        }
        if sel.effort.trim().is_empty() {
            return Err(format!("{agent_name} 的推理强度不能为空"));
        }
    }
    if let Some(sr) = semantic_router {
        if sr.model.trim().is_empty() {
            return Err("路由模型名不能为空".to_string());
        }
    }

    for entry in &mut cfg.agents {
        if let Some(sel) = selections.get(&entry.name) {
            if let Some(roles) = &sel.role_defaults {
                for setting in [roles.execute.as_ref(), roles.review.as_ref()].into_iter().flatten() {
                    if setting.model.as_deref().is_some_and(|m| dispatch_model(m).is_none())
                        || setting.effort.as_deref().is_some_and(|e| !crate::models::PROTOCOL_EFFORTS.contains(&e))
                    {
                        return Err(format!("{} 的角色模型或推理强度不可用", entry.name));
                    }
                }
                entry.role_defaults = Some(roles.clone());
            }
            entry.model = sel.model.trim().to_string();
            entry.effort = sel.effort.trim().to_ascii_lowercase();
            let mut effs: Vec<String> = sel
                .available_efforts
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            capabilities::sort_efforts(&mut effs);
            if !effs.is_empty() {
                entry.available_efforts = effs;
            }
        }
    }

    if let Some(sr) = semantic_router {
        cfg.semantic_router = normalize_semantic_router_config(sr);
    }
    if let Some(wd_enabled) = watchdog_enabled {
        cfg.watchdog_enabled = wd_enabled;
    }
    if let Some(fb_enabled) = llm_parser_fallback_enabled {
        cfg.llm_parser_fallback_enabled = fb_enabled;
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    let json = serde_json::to_string_pretty(&cfg)
        .map_err(|e| format!("序列化 agent-roles.json 失败: {e}"))?;
    let pending = path.with_extension("json.tmp");
    fs::write(&pending, json).and_then(|_| fs::rename(pending, path))
        .map_err(|_| "模型配置保存失败")?;
    Ok(cfg)
}

fn parse_agent_name(name: &str) -> Option<AgentKind> {
    match name.trim().to_ascii_lowercase().as_str() {
        "gemini" | "agy" => Some(AgentKind::Gemini),
        "gpt" | "codex" => Some(AgentKind::Gpt),
        "deepseek" | "claude" => Some(AgentKind::DeepSeek),
        _ => None,
    }
}

fn match_rules(
    haystack_lower: &str,
    rules: &[RoutingRule],
    allowed: Option<&[AgentKind]>,
) -> Option<AgentKind> {
    if haystack_lower.trim().is_empty() {
        return None;
    }
    let is_allowed = |kind: AgentKind| -> bool {
        kind.executable() && match allowed {
            Some(list) if !list.is_empty() => list.contains(&kind),
            _ => true,
        }
    };
    for rule in rules {
        for kw in &rule.keywords {
            let needle = kw.trim().to_ascii_lowercase();
            if !needle.is_empty() && haystack_lower.contains(&needle) {
                if let Some(kind) = parse_agent_name(&rule.agent) {
                    if is_allowed(kind) {
                        return Some(kind);
                    }
                }
            }
        }
    }
    None
}

pub(crate) fn role_selection(agent: AgentKind, role: crate::models::StepRole) -> Option<crate::models::RoleSelection> {
    let cfg = roles_lock().read().unwrap();
    let roles = cfg.agents.iter().find(|e| parse_agent_name(&e.name) == Some(agent))?.role_defaults.as_ref()?;
    match role {
        crate::models::StepRole::Execute => roles.execute.clone(),
        crate::models::StepRole::Review => roles.review.clone(),
    }
}

/// Official DeepSeek effort compatibility mapping:
/// minimal -> low, medium / xhigh -> high, max / ultra -> max, none -> none, low -> low.
pub fn map_deepseek_effort(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "disabled" => "none".to_string(),
        "minimal" | "low" => "low".to_string(),
        "medium" | "high" | "xhigh" => "high".to_string(),
        "max" | "ultra" => "max".to_string(),
        _ => "high".to_string(),
    }
}

/// Map the named protocol effort to the agent's closest available effort level.
/// When `protocol_effort` is `None`, uses the agent's configured default `effort` from `agent-roles.json`.
pub fn resolve_effort_and_model(
    agent: AgentKind,
    protocol_effort: Option<EffortLevel>,
) -> (Option<String>, Option<String>) {
    let cfg = get_roles_config();
    resolve_effort_and_model_from_cfg(&cfg, agent, protocol_effort)
}

fn resolve_effort_and_model_from_cfg(
    cfg: &RolesConfig,
    agent: AgentKind,
    protocol_effort: Option<EffortLevel>,
) -> (Option<String>, Option<String>) {
    let entry = cfg
        .agents
        .iter()
        .find(|e| parse_agent_name(&e.name) == Some(agent));

    let (configured_model, default_effort, mut available) = match entry {
        Some(e) => (
            Some(e.model.trim().to_string()).filter(|s| !s.is_empty() && s != "默认模型"),
            e.effort.trim().to_ascii_lowercase(),
            e.available_efforts.clone(),
        ),
        None => (fallback_builtin_model(agent), String::new(), Vec::new()),
    };
    capabilities::sort_efforts(&mut available);

    let effective_effort = match protocol_effort {
        None => {
            // No effort specified in step/local chat -> use configured default effort
            if !default_effort.is_empty() {
                if agent == AgentKind::DeepSeek {
                    Some(map_deepseek_effort(&default_effort))
                } else {
                    Some(default_effort)
                }
            } else {
                Some(default_builtin_effort(agent).to_string())
            }
        }
        Some(proto) if agent == AgentKind::DeepSeek => Some(map_deepseek_effort(proto.as_cli_str())),
        Some(proto) => Some(nearest_effort(proto.as_cli_str(), &available)),
    };

    (effective_effort, configured_model)
}

pub(crate) fn fallback_builtin_model(agent: AgentKind) -> Option<String> {
    match agent {
        AgentKind::Gemini => Some("gemini-4-hydrogen".to_string()),
        AgentKind::DeepSeek => Some("deepseek-v4-pro".to_string()),
        AgentKind::Gpt => Some(crate::models::DEFAULT_GPT_MODEL.to_string()),
    }
}

fn default_builtin_effort(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::DeepSeek => "high",
        AgentKind::Gemini | AgentKind::Gpt => "medium",
    }
}

pub fn default_model_for(agent: AgentKind, effort: Option<EffortLevel>) -> Option<String> {
    resolve_effort_and_model(agent, effort).1
}

/// Rule-based zero-token routing (routing rules unchanged).
/// Priority: explicit agent > enabled routing rules in order > default (Gemini).
pub fn route(
    explicit_agent: Option<AgentKind>,
    step_text: &str,
    task_desc: &str,
    explicit_model: Option<&str>,
    protocol_effort: Option<EffortLevel>,
) -> RouteDecision {
    route_with_allowed(
        explicit_agent,
        step_text,
        task_desc,
        explicit_model,
        protocol_effort,
        None,
    )
}

/// Mail can name custom model IDs, but an agent, effort or placeholder is not an ID.
pub(crate) fn dispatch_model(raw: &str) -> Option<&str> {
    let id = raw.trim();
    (id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || "-._:/@+".contains(c))
        && crate::parser::parse_agent_spec(id).is_none()
        && crate::parser::parse_effort(id).is_none()
        && !matches!(id.to_ascii_lowercase().as_str(), "default" | "none" | "null"))
        .then_some(id)
}

/// Rule-based routing constrained to allowed agents when auto-routing.
pub fn route_with_allowed(
    explicit_agent: Option<AgentKind>,
    step_text: &str,
    task_desc: &str,
    explicit_model: Option<&str>,
    protocol_effort: Option<EffortLevel>,
    allowed_agents: Option<&[AgentKind]>,
) -> RouteDecision {
    let cfg = get_roles_config();

    let is_allowed = |kind: AgentKind| -> bool {
        kind.executable() && match allowed_agents {
            Some(list) if !list.is_empty() => list.contains(&kind),
            _ => true,
        }
    };

    let (agent, auto_routed) = if let Some(explicit) = explicit_agent {
        (explicit, false)
    } else {
        let step_lower = step_text.to_ascii_lowercase();
        let desc_lower = task_desc.to_ascii_lowercase();

        let matched = match_rules(&step_lower, &cfg.routing, allowed_agents)
            .or_else(|| match_rules(&desc_lower, &cfg.routing, allowed_agents));

        let chosen = matched
            .or_else(|| parse_agent_name(&cfg.default_agent).filter(|&k| is_allowed(k)))
            .or_else(|| {
                allowed_agents
                    .and_then(|list| list.iter().copied().find(|kind| kind.executable()))
            })
            .unwrap_or(AgentKind::Gemini);
        (chosen, true)
    };

    let (mapped_effort, configured_model) =
        resolve_effort_and_model_from_cfg(&cfg, agent, protocol_effort);

    // Explicit model from DISPATCH step always takes precedence over agent-roles.json
    let model = explicit_model
        .and_then(dispatch_model)
        .map(str::to_owned)
        .or(configured_model);

    RouteDecision {
        agent,
        model,
        effective_effort: mapped_effort,
        auto_routed,
    }
}

pub fn route_auto(step_text: &str, effort: Option<EffortLevel>) -> (AgentKind, Option<String>) {
    let decision = route(None, step_text, "", None, effort);
    (decision.agent, decision.model)
}

/// DISPATCH preserves the requested effort independently of per-model mapping.
pub fn route_dispatch_with_allowed(
    explicit_agent: Option<AgentKind>,
    step_text: &str,
    task_desc: &str,
    explicit_model: Option<&str>,
    protocol_effort: Option<&str>,
    allowed_agents: Option<&[AgentKind]>,
) -> RouteDecision {
    let mut decision = route_with_allowed(
        explicit_agent, step_text, task_desc, explicit_model, None, allowed_agents,
    );
    if let Some(requested) = protocol_effort {
        decision.effective_effort = Some(resolve_dispatch_effort(
            decision.agent, decision.model.as_deref(), requested, &[],
        ));
    }
    decision
}

pub fn resolve_dispatch_effort(
    agent: AgentKind,
    model: Option<&str>,
    requested: &str,
    caps: &[AgentCapability],
) -> String {
    let requested = requested.trim().to_ascii_lowercase();
    // Preserve DeepSeek's official compatibility mapping independently of other agents.
    if agent == AgentKind::DeepSeek {
        return map_deepseek_effort(&requested);
    }
    let cfg = get_roles_config();
    let available = caps.iter().find(|c| c.agent == agent)
        .map(|cap| capabilities::efforts_for_model(cap, model.unwrap_or("")))
        .filter(|levels| !levels.is_empty())
        .or_else(|| cfg.agents.iter()
            .find(|e| parse_agent_name(&e.name) == Some(agent))
            .map(|e| e.available_efforts.as_slice()))
        .unwrap_or(&[]);
    nearest_effort(&requested, available)
}

fn nearest_effort(requested: &str, available: &[String]) -> String {
    let rank = capabilities::effort_rank(requested);
    available.iter()
        .filter(|level| crate::models::PROTOCOL_EFFORTS.iter().any(|e| level.trim().eq_ignore_ascii_case(e)))
        .filter(|level| requested != "high" || capabilities::effort_rank(level) <= rank)
        .min_by_key(|level| {
            let supported_rank = capabilities::effort_rank(level);
            (supported_rank.abs_diff(rank), supported_rank)
        })
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| requested.to_owned())
}

/// Return fallback agent from `agent-roles.json`.
/// GPT and disabled executors cannot participate on either side.
pub fn fallback_agent(agent: AgentKind) -> Option<AgentKind> {
    fallback_agent_with_allowed(agent, None)
}

pub fn fallback_agent_with_allowed(
    agent: AgentKind,
    allowed_agents: Option<&[AgentKind]>,
) -> Option<AgentKind> {
    if !agent.executable() || agent == AgentKind::Gpt {
        return None;
    }
    let cfg = get_roles_config();
    let key = agent.display_name();
    cfg.fallback
        .get(key)
        .and_then(|target| parse_agent_name(target))
        .filter(|&target| target.executable() && target != AgentKind::Gpt && target != agent)
        .filter(|&target| match allowed_agents {
            Some(list) if !list.is_empty() => list.contains(&target),
            _ => true,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn dispatch_effort_uses_target_model_and_nearest_supported_rank() {
        let mut caps = capabilities::default_capabilities();
        let cap = caps.iter_mut().find(|c| c.agent == AgentKind::Gpt).unwrap();
        cap.model_efforts.insert("restricted-model".into(), vec!["low".into(), "high".into(), "max".into()]);
        cap.model_efforts.insert("other-model".into(), vec!["ultra".into()]);
        for (requested, expected) in [("low", "low"), ("medium", "low"), ("high", "high"), ("xhigh", "high"), ("MAX", "max"), ("ultra", "max")] {
            assert_eq!(resolve_dispatch_effort(AgentKind::Gpt, Some("restricted-model"), requested, &caps), expected);
        }
        assert_eq!(resolve_dispatch_effort(AgentKind::Gpt, Some("other-model"), "low", &caps), "ultra");
        assert_eq!(resolve_dispatch_effort(AgentKind::Gpt, Some("other-model"), "high", &caps), "high");
        assert_eq!(nearest_effort("high", &["medium".into(), "max".into()]), "medium");
        assert_eq!(nearest_effort("low", &["none".into(), "minimal".into(), "medium".into()]), "medium");
        let legacy: crate::models::TaskStep = serde_json::from_value(serde_json::json!({
            "index": 1, "agent": "Gpt", "instruction": "check", "model": "restricted-model",
            "effort": "High", "explicit_effort": "High"
        })).unwrap();
        assert_eq!(resolve_dispatch_effort(legacy.agent, legacy.model.as_deref(), legacy.explicit_effort.as_deref().unwrap(), &caps), "high");
    }

    #[test]
    fn dispatch_deepseek_keeps_official_string_mapping() {
        for raw in ["low", "medium", "high", "xhigh", "max", "ultra"] {
            let decision = route_dispatch_with_allowed(Some(AgentKind::DeepSeek), "计算", "", None, Some(raw), None);
            assert_eq!(decision.effective_effort, Some(map_deepseek_effort(raw)));
        }
    }

    #[test]
    fn explicit_agent_overrides_keywords() {
        let (expected_high_eff, _) =
            resolve_effort_and_model(AgentKind::Gemini, Some(EffortLevel::High));
        let d = route(
            Some(AgentKind::Gemini),
            "审查这段算法代码",
            "数学证明",
            None,
            Some(EffortLevel::High),
        );
        assert_eq!(d.agent, AgentKind::Gemini);
        assert!(!d.auto_routed);
        assert!(d.model.is_some());
        assert_eq!(d.effective_effort, expected_high_eff);
    }

    #[test]
    fn gpt_review_keywords_win_first() {
        let d1 = route(None, "审查这段代码有没有 bug", "", None, Some(EffortLevel::Medium));
        assert_eq!(d1.agent, AgentKind::Gpt);
        assert!(d1.auto_routed);
        assert!(d1.model.is_some());
        assert_eq!(d1.effective_effort.as_deref(), Some("medium"));

        let d2 = route(None, "Please REVIEW this algorithm", "算法实现", None, Some(EffortLevel::High));
        assert_eq!(d2.agent, AgentKind::Gpt);
        assert_eq!(d2.effective_effort.as_deref(), Some("high"));

        let d3 = route(None, "验收结果", "", None, Some(EffortLevel::Low));
        assert_eq!(d3.agent, AgentKind::Gpt);
        assert_eq!(d3.effective_effort.as_deref(), Some("low"));
    }

    #[test]
    fn deepseek_reasoning_and_official_effort_mapping() {
        let (expected_default_eff, expected_default_model) =
            resolve_effort_and_model(AgentKind::DeepSeek, None);
        // Default effort from agent-roles.json when step omits effort
        assert_eq!(route(None, "用动态规划解背包问题", "", None, None).agent, AgentKind::Gemini);
        // Explicit legacy steps retain their identity for admission rejection.
        let d_default = route(Some(AgentKind::DeepSeek), "用动态规划解背包问题", "", None, None);
        assert_eq!(d_default.agent, AgentKind::DeepSeek);
        assert!(!d_default.auto_routed);
        assert_eq!(d_default.model, expected_default_model);
        assert_eq!(d_default.effective_effort, expected_default_eff);

        // Protocol Low -> low (not none), Medium -> high, High -> max
        let d_low = route(Some(AgentKind::DeepSeek), "设计算法", "", None, Some(EffortLevel::Low));
        assert_eq!(d_low.effective_effort.as_deref(), Some("low"));
        let d_med = route(Some(AgentKind::DeepSeek), "数学推理", "", None, Some(EffortLevel::Medium));
        assert_eq!(d_med.effective_effort.as_deref(), Some("high"));
        let d_high = route(Some(AgentKind::DeepSeek), "复杂逻辑证明", "", None, Some(EffortLevel::High));
        assert_eq!(d_high.effective_effort.as_deref(), Some("high"));

        // Official string mapping helper
        assert_eq!(map_deepseek_effort("minimal"), "low");
        assert_eq!(map_deepseek_effort("medium"), "high");
        assert_eq!(map_deepseek_effort("xhigh"), "high");
        assert_eq!(map_deepseek_effort("max"), "max");
        assert_eq!(map_deepseek_effort("ultra"), "max");
        assert_eq!(map_deepseek_effort("none"), "none");
    }

    #[test]
    fn default_routes_to_gemini() {
        let (agent, model) = route_auto("写个冒泡排序", None);
        assert_eq!(agent, AgentKind::Gemini);
        assert!(model.is_some());
    }

    #[test]
    fn fallback_rules_match_spec() {
        assert_eq!(fallback_agent(AgentKind::Gemini), None);
        assert_eq!(fallback_agent(AgentKind::DeepSeek), None);
        assert_eq!(fallback_agent(AgentKind::Gpt), None);
        assert_eq!(
            fallback_agent_with_allowed(AgentKind::Gemini, Some(&[AgentKind::Gemini, AgentKind::Gpt])),
            None
        );
    }

    #[test]
    fn auto_routing_respects_allowed_agents() {
        // GPT review keyword should skip GPT if only Gemini & DeepSeek are allowed
        let d1 = route_with_allowed(
            None,
            "审查这段代码",
            "",
            None,
            None,
            Some(&[AgentKind::Gemini, AgentKind::DeepSeek]),
        );
        assert_eq!(d1.agent, AgentKind::Gemini);
        assert!(d1.auto_routed);

        // Skip disabled entries even when they precede the only eligible agent.
        let d2 = route_with_allowed(
            None,
            "写个简单页面",
            "",
            None,
            None,
            Some(&[AgentKind::DeepSeek, AgentKind::Gpt]),
        );
        assert_eq!(d2.agent, AgentKind::Gpt);
    }

    #[test]
    fn desktop_gpt_and_router_edits_preserve_mobile_gemini_low() {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("harness_roles_t278_{stamp}.json"));
        fs::write(&path, EMBEDDED_ROLES_JSON).unwrap();
        let original: RolesConfig = serde_json::from_str(EMBEDDED_ROLES_JSON).unwrap();
        let mut mobile = selections(original.clone()).remove("Gemini").unwrap();
        mobile.effort = "low".into();
        let mobile = HashMap::from([("Gemini".into(), mobile)]);
        let changed = checked_save(&path, &settings_revision(&original), &mobile, None, None, None).unwrap();
        let mut gpt = selections(changed.clone()).remove("GPT").unwrap();
        gpt.effort = "medium".into();
        let desktop = HashMap::from([("GPT".into(), gpt)]);
        let saved = checked_save(&path, &settings_revision(&changed), &desktop, None, None, None).unwrap();
        let mut routing = saved.semantic_router.clone();
        routing.enabled = !routing.enabled;
        checked_save(&path, &settings_revision(&saved), &HashMap::new(), Some(&routing), None, None).unwrap();
        let reloaded: RolesConfig = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(reloaded.semantic_router.enabled, routing.enabled);
        for snapshot in [saved, reloaded] {
            let agents = selections(snapshot);
            assert_eq!(agents["GPT"].effort, "medium");
            assert_eq!(agents["Gemini"].effort, "low");
            assert_eq!(agents["Gemini"].available_efforts, mobile["Gemini"].available_efforts);
        }
    }

    #[test]
    fn mobile_model_merge_preserves_other_agents_and_rejects_stale_settings() {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("harness_roles_t264_{stamp}.json"));
        fs::write(&path, EMBEDDED_ROLES_JSON).unwrap();
        let original: RolesConfig = serde_json::from_str(EMBEDDED_ROLES_JSON).unwrap();
        let rev = settings_revision(&original);
        let edit = HashMap::from([("GPT".into(), AgentModelSelection {
            role_defaults: None,
            model: "gpt-test".into(), effort: "high".into(), available_efforts: vec!["low".into(),"high".into()],
        })]);
        let changed = checked_save(&path, &rev, &edit, None, None, None).unwrap();
        assert_ne!(settings_revision(&changed),rev);
        assert_eq!(changed.semantic_router, original.semantic_router);
        assert_eq!(changed.watchdog_enabled, original.watchdog_enabled);
        assert_eq!(changed.llm_parser_fallback_enabled, original.llm_parser_fallback_enabled);
        for (before,after) in original.agents.iter().zip(changed.agents.iter()) {
            if before.name == "GPT" {assert_eq!(after.model,"gpt-test");}
            else {assert_eq!(serde_json::to_value(before).unwrap(),serde_json::to_value(after).unwrap());}
        }
        let saved=fs::read(&path).unwrap();
        assert_eq!(checked_save(&path,&rev,&edit,None,Some(false),None).unwrap_err(), SETTINGS_CONFLICT);
        assert_eq!(fs::read(&path).unwrap(),saved);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn execution_and_review_settings_roundtrip_and_survive_legacy_edit() {
        let path = std::env::temp_dir().join(format!("harness-role-pair-{}.json",std::process::id()));
        fs::write(&path,EMBEDDED_ROLES_JSON).unwrap();
        let mut preferences = selections(serde_json::from_str(EMBEDDED_ROLES_JSON).unwrap());
        let original = preferences["GPT"].clone();
        let roles=serde_json::from_value(serde_json::json!({
            "execute":{"model":"first-model","effort":"high"},
            "review":{"model":"other-model","effort":"max"}
        })).unwrap();
        preferences.get_mut("GPT").unwrap().role_defaults=Some(roles);
        save_model_selections_to(&path,&preferences,None,None,None).unwrap();
        for _ in 0..2 {
            let saved=selections(serde_json::from_slice(&fs::read(&path).unwrap()).unwrap());
            let settings=saved["GPT"].role_defaults.as_ref().unwrap();
            assert_eq!(saved["GPT"].role_defaults,preferences["GPT"].role_defaults);
            assert_eq!(settings.execute.as_ref().unwrap().effort.as_deref(),Some("high"));
            assert_eq!(settings.review.as_ref().unwrap().model.as_deref(),Some("other-model"));
            save_model_selections_to(&path,&HashMap::from([("GPT".into(),original.clone())]),None,None,None).unwrap();
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_model_selections_roundtrip_and_validation() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("harness_roles_v32_{nanos}.json"));

        // Reject empty model
        let mut bad = HashMap::new();
        bad.insert(
            "GPT".to_string(),
            AgentModelSelection {
                role_defaults: None,
                model: "   ".to_string(),
                effort: "high".to_string(),
                available_efforts: vec!["low".into(), "high".into()],
            },
        );
        assert!(save_model_selections_to(&path, &bad, None, None, None).is_err());

        // Save valid pair and verify default effort & protocol mapping
        let mut good = HashMap::new();
        good.insert(
            "DeepSeek".to_string(),
            AgentModelSelection {
                role_defaults: None,
                model: "deepseek-flash".to_string(),
                effort: "none".to_string(),
                available_efforts: vec!["none".into(), "low".into(), "high".into(), "max".into()],
            },
        );
        good.insert(
            "GPT".to_string(),
            AgentModelSelection {
                role_defaults: None,
                model: "gpt-6.3-astra".to_string(),
                effort: "xhigh".to_string(),
                available_efforts: vec![
                    "low".into(),
                    "medium".into(),
                    "high".into(),
                    "xhigh".into(),
                    "max".into(),
                    "ultra".into(),
                ],
            },
        );
        let sr = SemanticRouterConfig {
            enabled: false,
            agent: "Gemini".to_string(),
            model: "gemini-3.8-flash".to_string(),
        };
        save_model_selections_to(&path, &good, Some(&sr), Some(false), Some(false)).unwrap();

        let saved: RolesConfig =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!saved.semantic_router.enabled);
        assert!(!saved.watchdog_enabled);
        assert!(!saved.llm_parser_fallback_enabled);
        assert_eq!(saved.semantic_router.agent, "Gemini");
        assert_eq!(saved.semantic_router.model, "gemini-3.8-flash");
        let (ds_eff, ds_model) =
            resolve_effort_and_model_from_cfg(&saved, AgentKind::DeepSeek, None);
        assert_eq!(ds_model.as_deref(), Some("deepseek-flash"));
        assert_eq!(ds_eff.as_deref(), Some("none"));

        let (gpt_eff, gpt_model) =
            resolve_effort_and_model_from_cfg(&saved, AgentKind::Gpt, None);
        assert_eq!(gpt_model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(gpt_eff.as_deref(), Some("xhigh"));
        let _ = fs::remove_file(&path);
    }
}
