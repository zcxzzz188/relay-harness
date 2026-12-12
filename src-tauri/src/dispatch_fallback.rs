use std::future::Future;
use std::time::Duration;

use serde_json::Value;

use crate::models::{
    DispatchTask, EffortLevel, ExecutionMode, ReturnFilesSpec, SemanticRouterConfig,
    TaskStep,
};
use crate::parser::{self, ParsedStepAgent};
use crate::router;
use crate::semantic_router;
use crate::watchdog;

pub const DISPATCH_FALLBACK_TIMEOUT_SECS: u64 = 15;
pub const DISPATCH_FALLBACK_MAX_TOKENS: u32 = 8192;
const DISPATCH_FALLBACK_MAX_CHARS: usize = 12_000;
pub const FALLBACK_SESSION_NOTICE: &str = "（规则解析失败，已由模型兜底解析）";

#[derive(Debug, Clone)]
pub struct FallbackAudit {
    pub rule_error: String,
    pub model_name: String,
    pub json_summary: Option<String>,
    pub finish_reason: Option<String>,
    pub validation_result: String,
}

impl FallbackAudit {
    pub fn to_log_lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!("[解析兜底] 触发模型兜底解析（模型：{}）", self.model_name),
            format!("[解析兜底] 规则解析错误：{}", self.rule_error),
        ];
        lines.push(format!("[解析兜底] finish_reason={}", self.finish_reason.as_deref().unwrap_or("unknown")));
        if let Some(ref js) = self.json_summary {
            lines.push(format!("[解析兜底] 模型返回 JSON 摘要：{}", js));
        } else {
            lines.push("[解析兜底] 模型返回 JSON 摘要：（无有效 JSON）".to_string());
        }
        lines.push(format!("[解析兜底] 验证结果：{}", self.validation_result));
        lines
    }
}

#[derive(Debug, Clone)]
pub struct TwoTierParseSuccess {
    pub task: DispatchTask,
    pub used_fallback: bool,
    pub fallback_audit: Option<FallbackAudit>,
}

#[derive(Debug, Clone)]
pub struct TwoTierParseFailure {
    pub error: String,
    pub fallback_audit: Option<FallbackAudit>,
}

/// Resolve the DeepSeek model for DISPATCH LLM fallback.
/// Reuses the semantic router's configured model regardless of whether semantic routing is enabled,
/// falling back to `deepseek-flash` (identical to watchdog).
pub fn resolve_fallback_model(sr_cfg: &SemanticRouterConfig) -> String {
    watchdog::resolve_watchdog_model(sr_cfg)
}

/// Build strict extraction-only prompts for the DeepSeek DISPATCH fallback parser.
pub fn build_fallback_prompts(body: &str, subject_task_id: &str) -> (String, String) {
    let system_prompt = r#"你是 DISPATCH 邮件结构化提取器，只负责把邮件原文里明确写出的任务信息提取为严格 JSON。
必须仅输出一个合法 JSON 对象，不要输出任何解释、注释或 markdown 代码块。

严格 Schema：
{
  "task_id": "字符串，任务编号",
  "task": "字符串，任务目标/描述",
  "session": "字符串或 null，会话名称",
  "admission": "字符串或 null，准入成员（如 Gemini、GPT）",
  "project": "字符串或 null，项目名称或本地目录路径",
  "execution_mode": "\"串行\" 或 \"并发\"，未明确写出时填 \"串行\"",
  "steps": [
    {
      "agent": "\"Gemini\" | \"DeepSeek\" | \"GPT\" | \"自动\" | null",
      "instruction": "字符串，该步骤明确要求做什么",
      "model": "字符串或 null，明确指定的模型名",
      "effort": "原文档位字符串：low/medium/high/xhigh/max/ultra 或 高/中/低；未指定为 null，不得压缩档位"
    }
  ],
  "requirements": "字符串或 null，明确写出的要求",
  "return": "字符串或 null，明确写出的返回内容说明",
  "return_files": "字符串或 null，如 \"审查所需\" 或文件路径列表",
  "checkpoints": "字符串或 null，检查点说明"
}

硬性约束（必须遵守）：
1. 只提取邮件原文里明确写了的内容，不要推测、不要补全、不要改写任务内容，不要增加原文没有的要求或审查步骤。
2. 邮件里没写的可选字段一律填 null，绝对不要编造。
3. 不要自己替用户选 agent：每个步骤的 agent 只从邮件原文里明确写出的名称中识别（Gemini / DeepSeek / GPT / 自动），未写出或认不出来时填 null。
4. task_id 必须与邮件标题中的任务编号一致（如正文未写任务编号，则使用标题中的任务编号；不要编造其他编号）。
5. 如果原文没有明确可执行步骤，steps 返回空数组 []，不要凭空编造步骤。"#;

    let user_prompt = format!(
        "邮件标题中的任务编号：{}\n\n邮件正文原文：\n{}\n\n请仅输出严格 JSON 对象：",
        subject_task_id.trim(),
        body.trim()
    );

    (system_prompt.to_string(), user_prompt)
}

/// Extract, parse, and strictly validate the model JSON into a `DispatchTask`.
/// Returns `Ok((DispatchTask, json_summary))` or `Err((reason, optional_json_summary))`.
pub fn parse_and_validate_fallback_json(
    raw_output: &str,
    expected_task_id: &str,
    reply_to: Option<&str>,
    email_id: &str,
) -> Result<(DispatchTask, String), (String, Option<String>)> {
    let Some(json_slice) = semantic_router::extract_json_object_slice(raw_output) else {
        return Err((
            format!(
                "模型返回内容未包含合法 JSON 对象：{}",
                truncate_single_line(raw_output, 160)
            ),
            None,
        ));
    };

    let json_summary = truncate_single_line(json_slice, 400);

    let val: Value = serde_json::from_str(json_slice).map_err(|e| {
        (
            format!("模型返回 JSON 反序列化失败：{e}"),
            Some(json_summary.clone()),
        )
    })?;

    let obj = val.as_object().ok_or_else(|| {
        (
            "模型返回 JSON 根节点不是对象".to_string(),
            Some(json_summary.clone()),
        )
    })?;

    // Hard rule 1: task_id must be non-empty AND match the email subject's task_id.
    let expected_tid = expected_task_id.trim();
    let parsed_tid = opt_string_field(obj, "task_id").unwrap_or_default();
    if parsed_tid.is_empty() {
        return Err((
            "模型解析结果验证不通过：task_id 为空".to_string(),
            Some(json_summary),
        ));
    }
    if expected_tid.is_empty() || parsed_tid != expected_tid {
        return Err((
            format!(
                "模型解析结果验证不通过：task_id（\"{}\"）与邮件标题任务编号（\"{}\"）不一致",
                parsed_tid, expected_tid
            ),
            Some(json_summary),
        ));
    }

    // Hard rule 2: task description must be non-empty.
    let description = opt_string_field(obj, "task").unwrap_or_default();
    if description.is_empty() {
        return Err((
            "模型解析结果验证不通过：任务描述（task）为空".to_string(),
            Some(json_summary),
        ));
    }

    // Hard rule 3: steps must exist and have at least 1 valid step with non-empty instruction.
    let steps_arr = obj
        .get("steps")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            (
                "模型解析结果验证不通过：缺少 steps 数组".to_string(),
                Some(json_summary.clone()),
            )
        })?;
    if steps_arr.is_empty() {
        return Err((
            "模型解析结果验证不通过：至少需要 1 个步骤（steps 为空）".to_string(),
            Some(json_summary),
        ));
    }

    let session_name = opt_string_field(obj, "session");
    let project_name = opt_string_field(obj, "project");
    let invalid = |msg: &str| (format!("模型解析结果验证不通过：{msg}"), Some(json_summary.clone()));
    let valid_text = |v: &Value| v.as_str().is_some_and(|s| {
        !s.trim().is_empty() && !s.trim().eq_ignore_ascii_case("null")
    });
    for field in ["admission", "return_files", "execution_mode"] {
        match obj.get(field) {
            None | Some(Value::Null) => {}
            Some(text) if valid_text(text) => {}
            Some(Value::Array(items)) if field != "execution_mode" && !items.is_empty()
                && items.iter().all(valid_text) => {}
            _ => return Err(invalid(field)),
        }
    }
    let admission_raw = opt_string_or_list_field(obj, "admission", "、");
    let allowed_agents = admission_raw.as_deref().map(|raw| parser::parse_allowed_agents(raw)
        .ok_or_else(|| invalid("准入列表包含未知 Agent"))).transpose()?;
    let mode = opt_string_field(obj, "execution_mode")
        .map(|s| parser::parse_execution_mode(&s)).transpose()
        .map_err(|e| invalid(&e))?.unwrap_or(ExecutionMode::Serial);
    let requirements = opt_string_field(obj, "requirements").unwrap_or_default();
    let expected_return = opt_string_field(obj, "return").unwrap_or_default();
    let checkpoints = opt_string_or_list_field(obj, "checkpoints", " / ").unwrap_or_default();
    let return_files: Option<ReturnFilesSpec> = parser::checked_return_files(
        &opt_string_or_list_field(obj, "return_files", "\n").unwrap_or_default()
    ).map_err(|e| invalid(&e))?;

    let is_single_step = steps_arr.len() == 1;
    let desc_ctx = if is_single_step {
        description.as_str()
    } else {
        ""
    };

    let mut parsed_steps: Vec<TaskStep> = Vec::with_capacity(steps_arr.len());
    for (idx, step_val) in steps_arr.iter().enumerate() {
        let step_obj = step_val.as_object().ok_or_else(|| {
            (
                format!("模型解析结果验证不通过：步骤 {} 不是 JSON 对象", idx + 1),
                Some(json_summary.clone()),
            )
        })?;

        let instruction = opt_string_field(step_obj, "instruction").unwrap_or_default();
        if instruction.is_empty() {
            return Err((
                format!("模型解析结果验证不通过：步骤 {} 缺少执行指令（instruction）", idx + 1),
                Some(json_summary),
            ));
        }

        for field in ["agent", "model", "effort"] {
            if step_obj.get(field).is_some_and(|v| !v.is_null() && !valid_text(v)) {
                return Err(invalid(field));
            }
        }
        let explicit_agent = match opt_string_field(step_obj, "agent") {
            None => None,
            Some(name) => match parser::parse_agent_spec(&name) {
                Some(ParsedStepAgent::Explicit(kind)) => Some(kind),
                Some(ParsedStepAgent::Auto) => None,
                None => return Err(invalid("步骤包含未知 Agent")),
            }
        };
        let explicit_model = opt_string_field(step_obj, "model");
        let explicit_effort = opt_string_field(step_obj, "effort")
            .map(|raw| parser::parse_effort(&raw).ok_or_else(|| invalid("步骤推理强度无效")))
            .transpose()?;

        let decision = router::route_dispatch_with_allowed(
            explicit_agent,
            &instruction,
            desc_ctx,
            explicit_model.as_deref(),
            explicit_effort.as_deref(),
            allowed_agents.as_deref(),
        );

        parsed_steps.push(TaskStep {
            index: idx + 1,
            agent: decision.agent,
            instruction,
            model: decision.model,
            effort: explicit_effort.as_deref().map(EffortLevel::from_protocol).unwrap_or(EffortLevel::Medium),
            effective_effort: decision.effective_effort,
            auto_routed: decision.auto_routed,
            explicit_model,
            explicit_effort,
        });
    }

    let reply_addr = reply_to
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();

    let task = DispatchTask {
        task_id: parsed_tid,
        description,
        mode,
        steps: parsed_steps,
        requirements,
        expected_return,
        checkpoints,
        reply_to: reply_addr,
        email_id: email_id.to_string(),
        session_name,
        project_name,
        allowed_agents,
        return_files,
        raw_attachments: Vec::new(),
        dispatch_attachments: Vec::new(),
        dispatch_attachment_notes: Vec::new(),
        dispatch_attachment_total_count: 0,
        send_mode: Default::default(),
        takeover: None,
    };

    Ok((task, json_summary))
}

/// Invoke DeepSeek directly via `semantic_router::call_deepseek_chat_api` (single call, 15s timeout, no retry).
pub async fn call_deepseek_fallback_raw(
    api_key: &str,
    model: &str,
    sys_prompt: &str,
    user_prompt: &str,
) -> Result<semantic_router::DeepSeekChatOutput, String> {
    tokio::time::timeout(
        Duration::from_secs(DISPATCH_FALLBACK_TIMEOUT_SECS),
        semantic_router::call_deepseek_chat_api_with_budget(api_key, model, sys_prompt, user_prompt, DISPATCH_FALLBACK_MAX_TOKENS),
    )
    .await
    .map_err(|_| {
        format!(
            "模型兜底解析调用超时（>{DISPATCH_FALLBACK_TIMEOUT_SECS} 秒）"
        )
    })?
}

/// Run Tier 2 fallback on a DISPATCH email that already failed Tier 1 rule parsing.
/// Accepts a pluggable async `invoke_model` for clean unit testing with mocks.
pub async fn run_fallback_after_rule_error<F, Fut>(
    body: &str,
    subject_task_id: &str,
    reply_to: Option<&str>,
    email_id: &str,
    rule_error: &str,
    model_name: &str,
    fallback_enabled: bool,
    invoke_model: F,
) -> Result<(DispatchTask, FallbackAudit), TwoTierParseFailure>
where
    F: FnOnce(String, String) -> Fut,
    Fut: Future<Output = Result<semantic_router::DeepSeekChatOutput, String>>,
{
    // Control messages must never be reinterpreted by the LLM as ordinary work.
    let has_control_fields = body.lines().any(|line| {
        ["操作", "接手步骤", "接手Agent", "发送方式", "模型", "推理强度"].iter().any(|key| {
            line.trim().strip_prefix(key).is_some_and(|rest| rest.trim_start().starts_with([':', '：']))
        })
    });
    if !fallback_enabled || has_control_fields || rule_error.starts_with("DISPATCH 校验失败") || rule_error == "主题与正文任务编号不一致" {
        return Err(TwoTierParseFailure {
            error: rule_error.to_string(),
            fallback_audit: None,
        });
    }

    if body.trim().chars().count() > DISPATCH_FALLBACK_MAX_CHARS {
        return Err(TwoTierParseFailure {
            error: format!("自由格式邮件超过 {DISPATCH_FALLBACK_MAX_CHARS} 字，无法完整解析，请使用编号步骤派发"),
            fallback_audit: None,
        });
    }
    let constraints = parser::fallback_constraints(body)
        .map_err(|error| TwoTierParseFailure { error, fallback_audit: None })?;
    let (sys_prompt, user_prompt) = build_fallback_prompts(body, subject_task_id);
    let raw_output = match invoke_model(sys_prompt, user_prompt).await {
        Ok(raw) => raw,
        Err(call_err) => {
            let audit = FallbackAudit {
                rule_error: rule_error.to_string(),
                model_name: model_name.to_string(),
                json_summary: None,
                finish_reason: None,
                validation_result: format!("调用失败：{call_err}"),
            };
            return Err(TwoTierParseFailure {
                error: format!("规则解析失败（{rule_error}）；模型兜底调用失败：{call_err}"),
                fallback_audit: Some(audit),
            });
        }
    };

    let validated = if raw_output.finish_reason.as_deref() == Some("length") {
        Err(("模型解析结果被截断，不能确认步骤完整性".into(), None))
    } else {
        parse_and_validate_fallback_json(&raw_output.content, subject_task_id, reply_to, email_id)
    };
    match validated {
        Ok((mut task, json_summary)) => {
            if constraints.session.is_some() { task.session_name = constraints.session; }
            if constraints.project.is_some() { task.project_name = constraints.project; }
            if let Some(mode) = constraints.mode { task.mode = mode; }
            if constraints.allowed.is_some() { task.allowed_agents = constraints.allowed; }
            if let Some(explicit) = constraints.files { task.return_files = explicit; }
            let audit = FallbackAudit {
                rule_error: rule_error.to_string(),
                model_name: model_name.to_string(),
                json_summary: Some(json_summary),
                finish_reason: raw_output.finish_reason,
                validation_result: format!("验证通过（共 {} 步）", task.steps.len()),
            };
            Ok((task, audit))
        }
        Err((val_err, json_summary)) => {
            let audit = FallbackAudit {
                rule_error: rule_error.to_string(),
                model_name: model_name.to_string(),
                json_summary,
                finish_reason: raw_output.finish_reason,
                validation_result: format!("失败：{val_err}"),
            };
            Err(TwoTierParseFailure {
                error: format!("规则解析失败（{rule_error}）；{val_err}"),
                fallback_audit: Some(audit),
            })
        }
    }
}

/// Complete two-tier DISPATCH parsing pipeline:
/// - Tier 1 (Rule): `parser::parse_dispatch_body`. If `Ok`, returns immediately (0 model calls, no fallback audit).
/// - Tier 2 (LLM fallback): Triggered ONLY when Tier 1 returns `Err` AND `fallback_enabled == true`.
pub async fn parse_dispatch_two_tier<F, Fut>(
    body: &str,
    subject_task_id: &str,
    reply_to: Option<&str>,
    email_id: &str,
    model_name: &str,
    fallback_enabled: bool,
    invoke_model: F,
) -> Result<TwoTierParseSuccess, TwoTierParseFailure>
where
    F: FnOnce(String, String) -> Fut,
    Fut: Future<Output = Result<semantic_router::DeepSeekChatOutput, String>>,
{
    match parser::parse_dispatch_body(body, Some(subject_task_id), reply_to, email_id) {
        Ok(task) => Ok(TwoTierParseSuccess {
            task,
            used_fallback: false,
            fallback_audit: None,
        }),
        Err(rule_err) => {
            let (task, audit) = run_fallback_after_rule_error(
                body,
                subject_task_id,
                reply_to,
                email_id,
                &rule_err,
                model_name,
                fallback_enabled,
                invoke_model,
            )
            .await?;
            Ok(TwoTierParseSuccess {
                task,
                used_fallback: true,
                fallback_audit: Some(audit),
            })
        }
    }
}

fn opt_string_field(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    let v = obj.get(key)?;
    match v {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("null") {
                None
            } else {
                Some(t.to_string())
            }
        }
        _ => None,
    }
}

fn opt_string_or_list_field(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    joiner: &str,
) -> Option<String> {
    let v = obj.get(key)?;
    match v {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("null") {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|item| item.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null"))
                .map(|s| s.to_string())
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(joiner))
            }
        }
        _ => None,
    }
}

fn truncate_single_line(s: &str, max_chars: usize) -> String {
    let single = s
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if single.chars().count() <= max_chars {
        single
    } else {
        let cut: String = single.chars().take(max_chars).collect();
        format!("{cut}...")
    }
}

#[cfg(test)]
mod tests {
    use crate::models::AgentKind;
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn fallback_preserves_the_same_named_efforts_as_rule_parser() {
        let (prompt, _) = build_fallback_prompts("检查", "T107");
        assert!(prompt.contains("low/medium/high/xhigh/max/ultra"));
        for raw in ["low", "medium", "high", "XHIGH", "max", "ultra", "低", "中", "高"] {
            let json = serde_json::json!({"task_id":"T107", "task":"检查", "steps":[{"agent":"GPT", "instruction":"检查", "model":"gpt-6.3-astra", "effort":raw}]}).to_string();
            let (fallback, _) = parse_and_validate_fallback_json(&json, "T107", None, "test").unwrap();
            let body = format!("任务编号：T107\n任务：检查\n步骤：\n1. GPT：检查，模型：gpt-6.3-astra，推理强度：{raw}");
            let rule = parser::parse_dispatch_body(&body, Some("T107"), None, "test").unwrap();
            assert_eq!(fallback.steps, rule.steps, "{raw}");
        }
    }

    #[tokio::test]
    async fn fallback_logs_finish_reason_for_success_and_empty_content() {
        for (content, reason) in [(r#"{"task_id":"T107","task":"检查","steps":[{"agent":"GPT","instruction":"检查"}]}"#, "stop"), ("", "length")] {
            let result = parse_dispatch_two_tier("自由格式", "T107", None, "test", "deepseek-flash", true,
                |_, _| async { Ok(semantic_router::DeepSeekChatOutput { content: content.into(), finish_reason: Some(reason.into()) }) }).await;
            let audit = if content.is_empty() { result.unwrap_err().fallback_audit.unwrap() } else { result.unwrap().fallback_audit.unwrap() };
            assert!(audit.to_log_lines().iter().any(|line| line.contains(&format!("finish_reason={reason}"))));
        }
    }

    fn model_output(content: String) -> semantic_router::DeepSeekChatOutput {
        semantic_router::DeepSeekChatOutput { content, finish_reason: Some("stop".into()) }
    }

    #[tokio::test]
    async fn rule_success_skips_model_for_both_classic_and_structured_formats() {
        let classic = r#"任务编号：T101
任务：修复登录页样式
会话：前端开发
执行方式：串行
步骤：
1. Gemini：修复按钮边距，模型：gemini-4-neon，推理强度：中
2. GPT：检查修改是否完整
"#;
        let structured = r#"任务编号：T102
任务：联机组件开发
项目：The.Binding.of.Isaac.Rebirth
会话：以撒联机开发
准入：Gemini、GPT
执行方式：串行
步骤：
步骤 1：agent Gemini；做什么：继续开发联机组件；模型：gemini-4-neon；推理强度：高
步骤 2：agent GPT；做什么：审查步骤 1 的改动；模型：gpt-6.3-astra；推理强度：中
返回文件：审查所需
"#;

        for (tid, body) in [("T101", classic), ("T102", structured)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_clone = calls.clone();
            let res = parse_dispatch_two_tier(
                body,
                tid,
                Some("user@example.com"),
                "uid:1:500",
                "deepseek-flash",
                true,
                move |_, _| async move {
                    calls_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(model_output("{}".to_string()))
                },
            )
            .await
            .expect("rule-valid DISPATCH must succeed");

            assert_eq!(calls.load(Ordering::SeqCst), 0, "model MUST NOT be called when rule succeeds");
            assert!(!res.used_fallback);
            assert!(res.fallback_audit.is_none());
            assert_eq!(res.task.task_id, tid);
            assert_eq!(res.task.steps.len(), 2);
        }
    }

    #[tokio::test]
    async fn rule_failure_triggers_model_fallback_and_maps_all_fields() {
        // Freeform wording that v6.4 rule parser intentionally cannot parse (no `步骤：` field, Chinese numeral `第一步`)
        let freeform = r#"嗨，麻烦跑一下 T201：
目标是给项目 The.Binding.of.Isaac.Rebirth 加上房间重连逻辑，放在「以撒联机开发」会话里，只允许 Gemini 和 GPT。
第一步：让 Gemini 先看代码并实现断线重连（用 gemini-4-neon，高强度）
第二步：找人做最终验收，模型和强度不限。
另外，记得把改动里审查所需的文件带回来。"#;

        // Confirm Tier 1 rule parser indeed fails on this freeform body
        assert!(parser::parse_dispatch_body(freeform, Some("T201"), None, "uid:1:501").is_err());

        let mock_json = r#"```json
{
  "task_id": "T201",
  "task": "给项目 The.Binding.of.Isaac.Rebirth 加上房间重连逻辑",
  "session": "以撒联机开发",
  "admission": "Gemini、GPT",
  "project": "The.Binding.of.Isaac.Rebirth",
  "execution_mode": "串行",
  "steps": [
    {
      "agent": "Gemini",
      "instruction": "先看代码并实现断线重连",
      "model": "gemini-4-neon",
      "effort": "高"
    },
    {
      "agent": null,
      "instruction": "做最终验收",
      "model": null,
      "effort": null
    }
  ],
  "requirements": null,
  "return": null,
  "return_files": "审查所需",
  "checkpoints": null
}
```"#;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let res = parse_dispatch_two_tier(
            freeform,
            "T201",
            Some("muse@example.com"),
            "uid:1:501",
            "deepseek-flash",
            true,
            move |_sys, _usr| async move {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                Ok(model_output(mock_json.to_string()))
            },
        )
        .await
        .expect("fallback should parse and validate cleanly");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(res.used_fallback);
        let audit = res.fallback_audit.expect("fallback audit must be present");
        assert!(audit.rule_error.contains("T201"));
        assert!(audit.validation_result.contains("验证通过"));
        assert!(audit.json_summary.is_some());

        let task = res.task;
        assert_eq!(task.task_id, "T201");
        assert_eq!(task.session_name.as_deref(), Some("以撒联机开发"));
        assert_eq!(task.project_name.as_deref(), Some("The.Binding.of.Isaac.Rebirth"));
        assert_eq!(
            task.allowed_agents,
            Some(vec![AgentKind::Gemini, AgentKind::Gpt])
        );
        assert_eq!(task.mode, ExecutionMode::Serial);
        assert_eq!(task.return_files, Some(ReturnFilesSpec::ReviewNeeded));
        assert_eq!(task.reply_to, "muse@example.com");
        assert_eq!(task.steps.len(), 2);
        assert_eq!(task.steps[0].agent, AgentKind::Gemini);
        assert_eq!(task.steps[0].model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(task.steps[0].effort, EffortLevel::High);
        assert!(!task.steps[0].auto_routed);
        // Step 2 had agent=null -> treated as auto-routed, keyword "验收" routes to GPT
        assert_eq!(task.steps[1].agent, AgentKind::Gpt);
        assert!(task.steps[1].auto_routed);
    }

    #[tokio::test]
    async fn validation_rejects_zero_steps_mismatched_task_id_and_empty_description() {
        let freeform = "第一步：让 Gemini 先看代码";

        // 1. Zero steps
        let err_zero = parse_dispatch_two_tier(
            freeform,
            "T202",
            None,
            "uid:1:502",
            "deepseek-flash",
            true,
            |_, _| async {
                Ok(model_output(r#"{"task_id":"T202","task":"看代码","steps":[]}"#.to_string()))
            },
        )
        .await
        .unwrap_err();
        assert!(err_zero.error.contains("验证不通过"));
        assert!(err_zero.error.contains("至少需要 1 个步骤"));
        assert!(err_zero.fallback_audit.is_some());

        // 2. Mismatched task_id (hallucinated by model)
        let err_mismatch = parse_dispatch_two_tier(
            freeform,
            "T202",
            None,
            "uid:1:502",
            "deepseek-flash",
            true,
            |_, _| async {
                Ok(model_output(r#"{"task_id":"T999","task":"看代码","steps":[{"agent":"Gemini","instruction":"先看代码"}]}"#.to_string()))
            },
        )
        .await
        .unwrap_err();
        assert!(err_mismatch.error.contains("验证不通过"));
        assert!(err_mismatch.error.contains("不一致"));

        // 3. Empty task description
        let err_empty_desc = parse_dispatch_two_tier(
            freeform,
            "T202",
            None,
            "uid:1:502",
            "deepseek-flash",
            true,
            |_, _| async {
                Ok(model_output(r#"{"task_id":"T202","task":"   ","steps":[{"agent":"Gemini","instruction":"先看代码"}]}"#.to_string()))
            },
        )
        .await
        .unwrap_err();
        assert!(err_empty_desc.error.contains("验证不通过"));
        assert!(err_empty_desc.error.contains("任务描述"));

        // An explicitly unknown agent must not be routed as Auto.
        let unknown_agent = parse_dispatch_two_tier(
            freeform,
            "T202",
            None,
            "uid:1:502",
            "deepseek-flash",
            true,
            |_, _| async {
                Ok(model_output(r#"{"task_id":"T202","task":"写代码","steps":[{"agent":"UnknownBot","instruction":"写一个解析函数"}]}"#.to_string()))
            },
        )
        .await
        .unwrap_err();
        assert!(unknown_agent.error.contains("未知 Agent"));
    }

    #[tokio::test]
    async fn freeform_fallback_keeps_explicit_admission_and_paths() {
        let body = "帮忙检查\n会话：原会话\n项目：原项目\n执行方式：并发\n准入：GPT\n返回文件：D:\\my reports\\one.md";
        let result = parse_dispatch_two_tier(body, "T196", None, "m", "test", true,
            |_, _| async { Ok(model_output(r#"{"task_id":"T196","task":"检查","session":"其他","project":"其他","execution_mode":"串行","steps":[{"agent":"GPT","instruction":"检查"}]}"#.into())) })
            .await.unwrap();
        assert_eq!(result.task.session_name.as_deref(), Some("原会话"));
        assert_eq!(result.task.project_name.as_deref(), Some("原项目"));
        assert_eq!(result.task.mode, ExecutionMode::Parallel);
        assert_eq!(result.task.allowed_agents, Some(vec![AgentKind::Gpt]));
        assert_eq!(result.task.return_files, Some(ReturnFilesSpec::Explicit(vec![r"D:\my reports\one.md".into()])));
    }

    #[tokio::test]
    async fn protocol_errors_cannot_be_reinterpreted_by_fallback() {
        for field in ["准入：GPT、unknown", "模型：wrong", "返回文件：*.md", "步骤：1. GPT：写，推理强度：maybe"] {
            let body = format!("任务：检查\n{field}");
            let error = parse_dispatch_two_tier(&body, "T196", None, "m", "test", true,
                |_, _| async { panic!("不得调用模型") }).await.unwrap_err();
            assert!(error.fallback_audit.is_none());
        }
        for field in [r#""admission":"GPT、unknown""#, r#""return_files":["relative.md"]"#,
                      r#""admission":[1]"#, r#""admission":[]"#, r#""admission":["GPT",""]"#,
                      r#""execution_mode":1"#, r#""execution_mode":"invalid""#] {
            let raw = format!(r#"{{"task_id":"T196","task":"检查","steps":[{{"instruction":"检查"}}],{field}}}"#);
            assert!(parse_and_validate_fallback_json(&raw, "T196", None, "m").is_err());
        }
    }

    #[tokio::test]
    async fn oversized_freeform_input_never_dispatches_partial_instructions() {
        let body = "检查".repeat(DISPATCH_FALLBACK_MAX_CHARS / 2) + "\n最后一步禁止发布";
        let err = parse_dispatch_two_tier(&body, "T196", None, "m", "test", true,
            |_, _| async { panic!("不得把截断后的正文传给模型") }).await.unwrap_err();
        assert!(err.error.contains("完整解析"));
        assert!(err.fallback_audit.is_none());
    }

    #[tokio::test]
    async fn truncated_fallback_must_not_dispatch_a_valid_prefix() {
        let error = parse_dispatch_two_tier("请检查", "T196", None, "m", "test", true, |_, _| async {
            Ok(semantic_router::DeepSeekChatOutput {
                content: r#"{"task_id":"T196","task":"检查","steps":[{"instruction":"检查"}]}"#.into(),
                finish_reason: Some("length".into()),
            })
        }).await.unwrap_err();
        assert!(error.error.contains("截断"));
        assert_eq!(error.fallback_audit.unwrap().finish_reason.as_deref(), Some("length"));
    }

    #[tokio::test]
    async fn model_call_error_timeout_and_invalid_json_fail_visibly() {
        let freeform = "第一步：让 Gemini 先看代码";

        // 1. Model HTTP/timeout error
        let err_call = parse_dispatch_two_tier(
            freeform,
            "T203",
            None,
            "uid:1:503",
            "deepseek-flash",
            true,
            |_, _| async { Err("模型兜底解析调用超时（>15 秒）".to_string()) },
        )
        .await
        .unwrap_err();
        assert!(err_call.error.contains("调用失败"));
        assert!(err_call.error.contains("超时"));
        assert!(err_call.fallback_audit.is_some());

        // 2. Non-JSON model response
        let err_bad_json = parse_dispatch_two_tier(
            freeform,
            "T203",
            None,
            "uid:1:503",
            "deepseek-flash",
            true,
            |_, _| async { Ok(model_output("抱歉，我无法解析这封邮件".to_string())) },
        )
        .await
        .unwrap_err();
        assert!(err_bad_json.error.contains("未包含合法 JSON"));
        assert!(err_bad_json.fallback_audit.is_some());
    }

    #[tokio::test]
    async fn disabled_fallback_switch_never_calls_model() {
        let freeform = "第一步：让 Gemini 先看代码";
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();

        let err = parse_dispatch_two_tier(
            freeform,
            "T204",
            None,
            "uid:1:504",
            "deepseek-flash",
            false,
            move |_, _| async move {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                Ok(model_output("{}".to_string()))
            },
        )
        .await
        .unwrap_err();

        assert_eq!(calls.load(Ordering::SeqCst), 0, "disabled fallback must not invoke model");
        assert!(err.fallback_audit.is_none());
        assert!(err.error.contains("未解析到任何有效步骤"));
    }

    #[test]
    fn fallback_model_reuses_semantic_router_ignoring_enabled_flag() {
        let sr_disabled = SemanticRouterConfig {
            enabled: false,
            agent: "DeepSeek".to_string(),
            model: "deepseek-v4-pro".to_string(),
        };
        assert_eq!(resolve_fallback_model(&sr_disabled), "deepseek-v4-pro");

        let sr_non_ds = SemanticRouterConfig {
            enabled: true,
            agent: "Gemini".to_string(),
            model: "gemini-3.8-flash".to_string(),
        };
        assert_eq!(resolve_fallback_model(&sr_non_ds), "deepseek-flash");
    }

    /// Real end-to-end DeepSeek fallback test (manual/ignored, requires DEEPSEEK_API_KEY or harness.config.json).
    #[tokio::test]
    #[ignore]
    async fn e2e_deepseek_dispatch_fallback_freeform_email() {
        let api_key = std::env::var("DEEPSEEK_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let cfg = crate::config::load_config();
                if cfg.deepseek_api_key.trim().is_empty() {
                    None
                } else {
                    Some(cfg.deepseek_api_key)
                }
            })
            .expect("DEEPSEEK_API_KEY or harness.config.json deepseek_api_key required");

        let sr_cfg = router::get_semantic_router_config();
        let model = resolve_fallback_model(&sr_cfg);
        let freeform = r#"哈喽，帮忙执行一下任务 T999：
本次目标是把 demo 仓库的 README 补齐并检查一下拼写。
放到会话「文档整理」里，项目是 harness-demo，只准入 Gemini 和 GPT，按顺序来：
第一步：让 Gemini 先读现有代码，补全 README 的安装和使用章节。
第二步：让 GPT 复查 README 有没有遗漏和错别字。
要求：改动尽量简洁，不要动源码。
返回文件：审查所需"#;

        assert!(parser::parse_dispatch_body(freeform, Some("T999"), None, "e2e-999").is_err());

        let api_key_clone = api_key.clone();
        let model_clone = model.clone();
        let res = parse_dispatch_two_tier(
            freeform,
            "T999",
            Some("user@example.com"),
            "e2e-999",
            &model,
            true,
            move |sys, usr| async move {
                call_deepseek_fallback_raw(&api_key_clone, &model_clone, &sys, &usr).await
            },
        )
        .await
        .expect("live DeepSeek fallback should succeed on freeform email");

        assert!(res.used_fallback);
        assert_eq!(res.task.task_id, "T999");
        assert!(!res.task.description.is_empty());
        assert_eq!(res.task.session_name.as_deref(), Some("文档整理"));
        assert_eq!(res.task.project_name.as_deref(), Some("harness-demo"));
        assert_eq!(res.task.steps.len(), 2);
        assert_eq!(res.task.steps[0].agent, AgentKind::Gemini);
        assert_eq!(res.task.steps[1].agent, AgentKind::Gpt);
        assert_eq!(res.task.return_files, Some(ReturnFilesSpec::ReviewNeeded));
    }
}
