use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::agent;
use crate::models::{AgentKind, AppConfig, ChatMessage, SemanticRouterConfig};
use crate::router;

pub const SEMANTIC_ROUTER_TIMEOUT_SECS: u64 = 15;
const DEEPSEEK_CHAT_COMPLETIONS_URL: &str = "https://api.deepseek.com/chat/completions";
const RECENT_CONTEXT_LIMIT: usize = 5;
const RECENT_MSG_MAX_CHARS: usize = 300;

#[cfg(test)]
tokio::task_local! {
    static DEEPSEEK_TEST_URL: String;
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct SemanticRouteOutcome {
    pub agents: Vec<AgentKind>,
    pub raw_output: String,
    pub router_label: String,
}

/// Build the system and user prompts for the semantic router model.
/// Strictly limited to routing judgment: never rewrites, answers, or modifies the user's task.
pub fn build_routing_prompts(
    user_message: &str,
    allowed_agents: &[AgentKind],
    recent_messages: &[ChatMessage],
    exclude_msg_id: Option<&str>,
) -> (String, String) {
    let roles_cfg = router::get_roles_config();

    let mut agent_lines = Vec::new();
    for kind in allowed_agents {
        let key_lower = kind.display_name().to_ascii_lowercase();
        let roles_desc = roles_cfg
            .agents
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(kind.display_name()))
            .map(|a| a.roles.join("、"))
            .unwrap_or_default();
        if roles_desc.is_empty() {
            agent_lines.push(format!("- {key_lower} ({})", kind.display_name()));
        } else {
            agent_lines.push(format!(
                "- {key_lower} ({})：擅长 {}",
                kind.display_name(),
                roles_desc
            ));
        }
    }

    let default_target = if allowed_agents.contains(&AgentKind::Gemini) {
        "gemini"
    } else {
        allowed_agents
            .first()
            .map(|a| match a {
                AgentKind::Gemini => "gemini",
                AgentKind::Gpt => "gpt",
                AgentKind::DeepSeek => "deepseek",
            })
            .unwrap_or("gemini")
    };

    let system_prompt = format!(
        "你是消息路由器，只负责决定把用户的消息派发给哪些准入 agent，不要回答问题，不要改写任务。\n\
仅输出一个严格 JSON 对象，格式为 {{\"agents\": [...]}}，不要输出任何额外解释。\n\
可用取值：\n\
- \"all\"：当用户向全部/所有/大家/全体/各位/所有模型提问或广播时返回 {{\"agents\": [\"all\"]}}\n\
- 单个或多个准入 agent 名称（小写：gemini / gpt / deepseek），按用户点名、角色指代（如写代码的、审查的、算算法的）或最近对话上下文指代（如继续、你接着说）决定。\n\
- 如果意思不明确，默认返回 {{\"agents\": [\"{default_target}\"]}}，不要返回空列表。"
    );

    let eligible_recent: Vec<&ChatMessage> = recent_messages
        .iter()
        .filter(|m| !m.is_status && !m.is_queued)
        .filter(|m| exclude_msg_id.map(|id| m.id != id).unwrap_or(true))
        .collect();
    let start_idx = eligible_recent.len().saturating_sub(RECENT_CONTEXT_LIMIT);
    let tail_recent = &eligible_recent[start_idx..];

    let mut user_sections = Vec::new();
    user_sections.push(format!("本会话准入 agent 及职责：\n{}", agent_lines.join("\n")));

    if !tail_recent.is_empty() {
        let mut hist_lines = Vec::new();
        for m in tail_recent {
            let text = truncate_chars(m.content.trim(), RECENT_MSG_MAX_CHARS);
            if !text.is_empty() {
                hist_lines.push(format!("[{}] {}", m.sender.display_name(), text));
            }
        }
        if !hist_lines.is_empty() {
            user_sections.push(format!("最近对话消息：\n{}", hist_lines.join("\n")));
        }
    }

    user_sections.push(format!("用户当前消息：\n{}", user_message.trim()));
    user_sections.push("请输出 JSON：".to_string());

    (system_prompt, user_sections.join("\n\n"))
}

/// Parse strict `{"agents": [...]}` JSON from router model output and filter strictly against `allowed_agents`.
/// Returns `None` if parsing fails, `agents` is empty, or nothing valid remains after allow-list filtering.
pub fn parse_semantic_route_json(raw: &str, allowed_agents: &[AgentKind]) -> Option<Vec<AgentKind>> {
    if allowed_agents.is_empty() {
        return None;
    }
    let json_str = extract_json_object_slice(raw)?;
    let val: serde_json::Value = serde_json::from_str(json_str).ok()?;
    let arr = val.get("agents")?.as_array()?;
    if arr.is_empty() {
        return None;
    }

    let mut result = Vec::new();
    for item in arr {
        let Some(token) = item.as_str() else {
            continue;
        };
        let norm = token.trim().to_ascii_lowercase();
        if norm.is_empty() {
            continue;
        }
        if matches!(norm.as_str(), "all" | "全部" | "所有" | "everyone" | "*") {
            return Some(allowed_agents.to_vec());
        }
        let parsed = match norm.as_str() {
            "gemini" | "agy" => Some(AgentKind::Gemini),
            "gpt" | "codex" => Some(AgentKind::Gpt),
            "deepseek" | "claude" => Some(AgentKind::DeepSeek),
            _ => None,
        };
        if let Some(kind) = parsed {
            if allowed_agents.contains(&kind) && !result.contains(&kind) {
                result.push(kind);
            }
        }
    }

    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}

pub(crate) fn extract_json_object_slice(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Strip markdown code fence if wrapped
    let body = if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest
            .find('\n')
            .map(|i| &rest[i + 1..])
            .unwrap_or(rest);
        after_lang
            .rsplit_once("```")
            .map(|(inner, _)| inner.trim())
            .unwrap_or(after_lang.trim())
    } else {
        trimmed
    };

    let start = body.find('{')?;
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for (offset, ch) in body[start..].char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&body[start..=start + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Invoke the configured semantic router model with a hard 15-second timeout.
/// Returns `Ok(SemanticRouteOutcome)` with validated allowed agents, or `Err(reason)` to trigger rule fallback.
pub async fn route_with_model(
    router_cfg: &SemanticRouterConfig,
    app_cfg: &AppConfig,
    workdir: &Path,
    user_message: &str,
    allowed_agents: &[AgentKind],
    recent_messages: &[ChatMessage],
    exclude_msg_id: Option<&str>,
) -> Result<SemanticRouteOutcome, String> {
    if !router_cfg.enabled {
        return Err("语义路由已关闭".to_string());
    }
    if allowed_agents.is_empty() {
        return Err("当前会话无准入 agent".to_string());
    }

    let router_agent = parse_router_agent(&router_cfg.agent);
    let model = router_cfg.model.trim().to_string();
    if model.is_empty() {
        return Err("未配置路由模型名".to_string());
    }
    let mut router_label = format!("{}/{}", router_agent.display_name(), model);

    let (sys_prompt, user_prompt) =
        build_routing_prompts(user_message, allowed_agents, recent_messages, exclude_msg_id);

    let call_future = async {
        match router_agent {
            AgentKind::DeepSeek => {
                let output =
                    call_deepseek_chat_api(&app_cfg.deepseek_api_key, &model, &sys_prompt, &user_prompt)
                        .await?;
                router_label.push_str(&format!(
                    "; finish_reason={}",
                    output.finish_reason.as_deref().unwrap_or("unknown")
                ));
                Ok(output.content)
            }
            AgentKind::Gemini => call_agy_router(&model, &sys_prompt, &user_prompt, workdir).await,
            AgentKind::Gpt => call_codex_router(&model, &sys_prompt, &user_prompt, workdir).await,
        }
    };

    let raw_output = tokio::time::timeout(
        Duration::from_secs(SEMANTIC_ROUTER_TIMEOUT_SECS),
        call_future,
    )
    .await
    .map_err(|_| format!("路由模型 ({router_label}) 调用超时（>{SEMANTIC_ROUTER_TIMEOUT_SECS}秒）"))??;

    let agents = parse_semantic_route_json(&raw_output, allowed_agents).ok_or_else(|| {
        format!(
            "路由模型 ({router_label}) 返回内容无法解析出有效准入 agent: {}",
            truncate_chars(&raw_output, 160)
        )
    })?;

    Ok(SemanticRouteOutcome {
        agents,
        raw_output,
        router_label,
    })
}

fn parse_router_agent(raw: &str) -> AgentKind {
    match raw.trim().to_ascii_lowercase().as_str() {
        "gemini" | "agy" => AgentKind::Gemini,
        "gpt" | "codex" => AgentKind::Gpt,
        _ => AgentKind::DeepSeek,
    }
}

#[derive(Debug, Deserialize)]
struct DeepSeekChatResp {
    #[serde(default)]
    choices: Vec<DeepSeekChoice>,
}

#[derive(Debug, Deserialize)]
struct DeepSeekChoice {
    message: DeepSeekMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeepSeekMessage {
    #[serde(default)]
    content: Option<String>,
}

pub(crate) async fn call_deepseek_chat_api(
    api_key: &str,
    model: &str,
    sys_prompt: &str,
    user_prompt: &str,
) -> Result<DeepSeekChatOutput, String> {
    let output = call_deepseek_chat_api_with_budget(api_key, model, sys_prompt, user_prompt, 8192).await?;
    let finish_reason = output.finish_reason.as_deref().unwrap_or("unknown");
    if finish_reason == "length" {
        return Err(format!("DeepSeek 判断返回内容被截断（finish_reason={finish_reason}）"));
    }
    if output.content.is_empty() {
        return Err(format!("DeepSeek 判断返回空内容（finish_reason={finish_reason}）"));
    }
    Ok(output)
}

#[derive(Debug, Clone)]
pub struct DeepSeekChatOutput {
    pub content: String,
    pub finish_reason: Option<String>,
}

pub(crate) async fn call_deepseek_chat_api_with_budget(
    api_key: &str,
    model: &str,
    sys_prompt: &str,
    user_prompt: &str,
    max_tokens: u32,
) -> Result<DeepSeekChatOutput, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("未配置 DeepSeek API key".to_string());
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(SEMANTIC_ROUTER_TIMEOUT_SECS))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))?;

    let payload = json!({
        "model": model,
        "messages": [
            { "role": "system", "content": sys_prompt },
            { "role": "user", "content": user_prompt }
        ],
        "temperature": 0.0,
        "max_tokens": max_tokens,
        "response_format": { "type": "json_object" }
    });

    let url = DEEPSEEK_CHAT_COMPLETIONS_URL;
    #[cfg(test)]
    let url = DEEPSEEK_TEST_URL.try_with(Clone::clone).unwrap_or_else(|_| url.to_string());
    let resp = client
        .post(url)
        .bearer_auth(key)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("请求 DeepSeek API 失败: {e}"))?;

    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("读取 DeepSeek API 响应失败: {e}"))?;

    if !status.is_success() {
        return Err(format!(
            "DeepSeek API 返回 HTTP {}: {}",
            status.as_u16(),
            truncate_chars(&text, 200)
        ));
    }

    let parsed: DeepSeekChatResp = serde_json::from_str(&text)
        .map_err(|e| format!("解析 DeepSeek API JSON 失败: {e}"))?;
    let choice = parsed
        .choices
        .into_iter()
        .next();
    let finish_reason = choice.as_ref().and_then(|c| c.finish_reason.clone());
    let content = choice.and_then(|c| c.message.content)
        .unwrap_or_default()
        .trim()
        .to_string();

    Ok(DeepSeekChatOutput { content, finish_reason })
}

async fn call_agy_router(
    model: &str,
    sys_prompt: &str,
    user_prompt: &str,
    workdir: &Path,
) -> Result<String, String> {
    let binary = agent::resolve_cli_binary(AgentKind::Gemini)
        .ok_or_else(|| "未找到 agy 命令".to_string())?;
    let combined = format!("{sys_prompt}\n\n{user_prompt}");

    let mut cmd = Command::new(&binary);
    cmd.args([
        "--dangerously-skip-permissions",
        "--output-format",
        "json",
        "--model",
        model,
        "--effort",
        "low",
        &format!("--print={combined}"),
    ])
    .current_dir(workdir)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .await
        .map_err(|e| format!("启动 agy 路由失败: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        return Err(format!("agy 路由调用失败: {}", truncate_chars(&format!("{stderr} {stdout}"), 200)));
    }
    let (parsed, _) = agent::parse_cli_structured_output(AgentKind::Gemini, &stdout, None);
    Ok(parsed)
}

async fn call_codex_router(
    model: &str,
    sys_prompt: &str,
    user_prompt: &str,
    workdir: &Path,
) -> Result<String, String> {
    let binary = agent::resolve_cli_binary(AgentKind::Gpt)
        .ok_or_else(|| "未找到 codex 命令".to_string())?;
    let combined = format!("{sys_prompt}\n\n{user_prompt}");

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let out_file = std::env::temp_dir()
        .join(format!("harness_route_codex_{}_{}.txt", std::process::id(), unique));

    let mut cmd = Command::new(&binary);
    cmd.args([
        "exec",
        "--skip-git-repo-check",
        "--ephemeral",
        "--color",
        "never",
        "--approve-for-me",
        "-o",
        &out_file.display().to_string(),
        "-m",
        model,
        "-c",
        "model_reasoning_effort=\"low\"",
        "-",
    ])
    .current_dir(workdir)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 codex 路由失败: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(combined.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(|e| format!("等待 codex 路由结束失败: {e}"))?;
    let file_text = std::fs::read_to_string(&out_file).ok();
    let _ = std::fs::remove_file(&out_file);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("codex 路由调用失败: {}", truncate_chars(&stderr, 200)));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(file_text
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(stdout))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let cut: String = trimmed.chars().take(max_chars).collect();
    format!("{cut}...")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ChatSender;

    async fn call_judgment_with_mock_response(
        use_watchdog: bool,
        content: Option<&str>,
        finish_reason: Option<&str>,
    ) -> (Result<String, String>, serde_json::Value) {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/chat/completions", listener.local_addr().unwrap());
        let body = json!({
            "choices": [{"message": {"content": content}, "finish_reason": finish_reason}]
        }).to_string();
        let request = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let header_end = loop {
                assert!(socket.read_buf(&mut bytes).await.unwrap() > 0);
                if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break end + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let content_len: usize = headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            }).unwrap();
            while bytes.len() < header_end + content_len {
                assert!(socket.read_buf(&mut bytes).await.unwrap() > 0);
            }
            let payload = serde_json::from_slice(&bytes[header_end..header_end + content_len]).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            payload
        });

        let result = DEEPSEEK_TEST_URL.scope(url, async {
            if use_watchdog {
                crate::watchdog::evaluate_with_deepseek("test-key", "test-model", &crate::watchdog::WatchdogInput {
                    task_description: "测试任务".into(),
                    elapsed_secs: 1800,
                    trigger: crate::watchdog::WatchdogTriggerKind::Periodic,
                    trajectory_text: "cargo test".into(),
                    event_count: 1,
                    current_command: None,
                }).await.map(|decision| decision.reason)
            } else {
                route_with_model(
                    &SemanticRouterConfig {
                        enabled: true,
                        agent: "DeepSeek".into(),
                        model: "test-model".into(),
                    },
                    &AppConfig { deepseek_api_key: "test-key".into(), ..Default::default() },
                    Path::new("."), "测试路由", &[AgentKind::Gpt], &[], None,
                ).await.map(|outcome| outcome.router_label)
            }
        }).await;
        let payload = tokio::time::timeout(Duration::from_secs(5), request).await.unwrap().unwrap();
        (result, payload)
    }

    #[tokio::test]
    async fn routing_and_watchdog_send_8192_tokens_and_record_finish_reason() {
        for (use_watchdog, content) in [
            (false, r#"{"agents":["gpt"]}"#),
            (true, r#"{"verdict":"progressing","confidence":"high","reason":"测试通过"}"#),
        ] {
            let (result, payload) = call_judgment_with_mock_response(use_watchdog, Some(content), Some("stop")).await;
            assert_eq!(payload["max_tokens"], 8192);
            assert_eq!(payload["model"], "test-model");
            assert_eq!(payload["response_format"]["type"], "json_object");
            assert!(result.unwrap().contains("finish_reason=stop"));
        }
    }

    #[tokio::test]
    async fn routing_and_watchdog_errors_include_finish_reason() {
        for use_watchdog in [false, true] {
            let valid_content = if use_watchdog {
                r#"{"verdict":"progressing","confidence":"high","reason":"测试通过"}"#
            } else {
                r#"{"agents":["gpt"]}"#
            };
            for (content, finish_reason) in [
                (Some(""), Some("length")),
                (None, Some("length")),
                (Some(valid_content), Some("length")),
                (Some(" \n "), Some("stop")),
                (None, None),
                (Some("invalid json"), Some("stop")),
            ] {
                let (result, _) = call_judgment_with_mock_response(use_watchdog, content, finish_reason).await;
                let err = result.unwrap_err();
                assert!(err.contains(&format!("finish_reason={}", finish_reason.unwrap_or("unknown"))), "{err}");
                if finish_reason == Some("length") {
                    assert!(err.contains("被截断"), "{err}");
                }
            }
        }
    }

    #[test]
    fn parse_strict_and_fenced_json_and_enforce_allowlist() {
        let all = AgentKind::all();
        assert_eq!(
            parse_semantic_route_json(r#"{"agents": ["gemini", "gpt"]}"#, &all),
            Some(vec![AgentKind::Gemini, AgentKind::Gpt])
        );
        assert_eq!(
            parse_semantic_route_json("```json\n{\"agents\": [\"all\"]}\n```", &all),
            Some(all.clone())
        );

        // Restricted allow-list drops disallowed & unknown agents
        let restricted = vec![AgentKind::Gemini, AgentKind::DeepSeek];
        assert_eq!(
            parse_semantic_route_json(r#"{"agents": ["gpt", "unknown", "deepseek"]}"#, &restricted),
            Some(vec![AgentKind::DeepSeek])
        );
        // All returned agents disallowed -> returns None to trigger rule fallback
        assert_eq!(
            parse_semantic_route_json(r#"{"agents": ["gpt"]}"#, &restricted),
            None
        );
        // Empty array / malformed JSON -> returns None to trigger rule fallback
        assert_eq!(parse_semantic_route_json(r#"{"agents": []}"#, &all), None);
        assert_eq!(parse_semantic_route_json("not json at all", &all), None);
    }

    #[test]
    fn routing_prompt_includes_recent_5_non_status_and_allowed_only() {
        let mut msgs = Vec::new();
        for i in 1..=7 {
            msgs.push(ChatMessage {
                id: format!("m-{i}"),
                sender: ChatSender::Me,
                content: format!("history line {i}"),
                timestamp: "2026-11-23 20:00:00".into(),
                task_id: None,
                attachments: Vec::new(),
                is_status: false,
                process_events: Vec::new(),
                process_duration_secs: None,
                is_queued: false,
            });
        }
        msgs.push(ChatMessage {
            id: "st-1".into(),
            sender: ChatSender::Gemini,
            content: "执行中…".into(),
            timestamp: "2026-11-23 20:00:01".into(),
            task_id: None,
            attachments: Vec::new(),
            is_status: true,
            process_events: Vec::new(),
            process_duration_secs: None,
            is_queued: false,
        });

        let (sys, user) = build_routing_prompts(
            "你接着说",
            &[AgentKind::Gemini, AgentKind::Gpt],
            &msgs,
            Some("m-7"),
        );
        assert!(sys.contains("{\"agents\": [...]}"));
        assert!(user.contains("gemini (Gemini)"));
        assert!(user.contains("gpt (GPT)"));
        assert!(!user.contains("deepseek (DeepSeek)"));
        assert!(!user.contains("history line 1"));
        assert!(user.contains("history line 2"));
        assert!(user.contains("history line 6"));
        assert!(!user.contains("history line 7"));
        assert!(!user.contains("执行中…"));
    }

    #[tokio::test]
    async fn disabled_or_missing_key_falls_back_cleanly() {
        let cfg = AppConfig::default();
        let disabled = SemanticRouterConfig {
            enabled: false,
            ..Default::default()
        };
        let err = route_with_model(
            &disabled,
            &cfg,
            Path::new("."),
            "全部回答一下",
            &AgentKind::all(),
            &[],
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("已关闭"));

        let enabled_no_key = SemanticRouterConfig::default();
        let err2 = route_with_model(
            &enabled_no_key,
            &cfg,
            Path::new("."),
            "全部回答一下",
            &AgentKind::all(),
            &[],
            None,
        )
        .await
        .unwrap_err();
        assert!(err2.contains("API key"));
    }

    /// Real DeepSeek semantic router verification (run with `cargo test e2e_semantic_router_live -- --ignored --nocapture`).
    #[tokio::test]
    #[ignore]
    async fn e2e_semantic_router_live() {
        let mut cfg = crate::config::load_config();
        if cfg.deepseek_api_key.trim().is_empty() {
            if let Ok(appdata) = std::env::var("APPDATA") {
                let p = std::path::PathBuf::from(appdata)
                    .join("Harness")
                    .join(crate::config::CONFIG_FILE_NAME);
                cfg = crate::config::load_config_from(&p);
            }
        }
        assert!(
            !cfg.deepseek_api_key.trim().is_empty(),
            "DeepSeek API key required for live semantic router test"
        );
        let sr = SemanticRouterConfig {
            enabled: true,
            agent: "DeepSeek".to_string(),
            model: "deepseek-flash".to_string(),
        };
        let all = AgentKind::all();

        let cases: &[(&str, Vec<AgentKind>)] = &[
            ("全部agent 回答一下是否收到", all.clone()),
            (
                "让写代码的那个和审查的都看一下这段代码",
                vec![AgentKind::Gemini, AgentKind::Gpt],
            ),
            ("大家都回一下", all.clone()),
            ("gemini和gpt 你们回一下", vec![AgentKind::Gemini, AgentKind::Gpt]),
        ];

        for (msg, expected) in cases {
            let t0 = std::time::Instant::now();
            let out = route_with_model(&sr, &cfg, Path::new("."), msg, &all, &[], None)
                .await
                .unwrap_or_else(|e| panic!("semantic router failed for '{msg}': {e}"));
            println!(
                "[LIVE ROUTER] '{}' -> {:?} in {:?} (raw={})",
                msg,
                out.agents,
                t0.elapsed(),
                out.raw_output
            );
            assert_eq!(out.agents.len(), expected.len(), "mismatch for '{msg}': {:?}", out.agents);
            for a in expected {
                assert!(out.agents.contains(a), "missing {a:?} for '{msg}': {:?}", out.agents);
            }
        }
    }
}
