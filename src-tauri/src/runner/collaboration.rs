//! Two explicit roles share a goal. The review is a fresh read-only assignment.
use super::*;
use crate::models::{MessageTurnMeta, ReviewOutcome, PROTOCOL_EFFORTS};

fn promote(level: &str) -> &'static str {
    let index = PROTOCOL_EFFORTS
        .iter()
        .position(|v| *v == level)
        .unwrap_or(1);
    PROTOCOL_EFFORTS[(index + 1).min(4)]
}

fn suggested(goal: &str) -> &'static str {
    if goal.chars().count() > 300
        || ["并发", "迁移", "重构", "跨端", "架构", "回归"]
            .iter()
            .any(|w| goal.contains(w))
    {
        "high"
    } else if goal.chars().count() <= 24
        && ["说明", "解释", "翻译", "摘要"]
            .iter()
            .any(|w| goal.contains(w))
    {
        "low"
    } else {
        "medium"
    }
}

pub(super) fn steps(
    resolver: &turn::FieldDefaultsResolver,
    roles: &mobile::CollabRoles,
    goal: &str,
) -> Vec<TaskStep> {
    let mut next = promote(suggested(goal));
    let mut steps = Vec::with_capacity(2);
    for (role, choice) in [
        (StepRole::Execute, &roles.execute),
        (StepRole::Review, &roles.review),
    ] {
        let saved = router::role_selection(choice.agent, role);
        let model = choice
            .selection
            .model
            .clone()
            .or_else(|| saved.as_ref()?.model.clone());
        let configured = choice.selection.effort.clone().or_else(|| saved?.effort);
        let automatic = configured.is_none();
        let effort = configured.unwrap_or_else(|| next.into());
        next = promote(&effort);
        let mut step = resolver.step(
            steps.len() + 1,
            choice.agent,
            goal.to_owned(),
            false,
            model,
            Some(effort),
        );
        // A sparse capability list can otherwise map an automatic max to ultra.
        if automatic && step.is_ultra_effort() {
            let levels = resolver
                .0
                .iter()
                .find(|c| c.agent == step.agent)
                .map(|cap| {
                    capabilities::efforts_for_model(cap, step.model.as_deref().unwrap_or(""))
                })
                .unwrap_or_default();
            let level = PROTOCOL_EFFORTS[..5]
                .iter()
                .rev()
                .find(|&&name| levels.iter().any(|level| level == name))
                .copied()
                .unwrap_or_else(|| step.requested_effort());
            step.effective_effort = Some(level.to_owned());
        }
        step.role = Some(role);
        steps.push(step);
    }
    steps
}

async fn git(root: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new("git");
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let output = cmd
        .current_dir(root)
        .args(["--no-optional-locks", "-c", "core.quotePath=false"])
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn excerpt(text: &str) -> String {
    const LIMIT: usize = 12000;
    if text.len() <= LIMIT {
        return text.to_owned();
    }
    format!(
        "{}\n（这里只列出部分内容，请在工作目录核对完整变更。）",
        &text[..text.floor_char_boundary(LIMIT)]
    )
}

pub(super) async fn role_context(
    root: &Path,
    inputs: &[Attachment],
    step: &TaskStep,
    execution: Option<&ChatMessage>,
) -> String {
    let paths = inputs
        .iter()
        .map(|a| a.file_path.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut text = format!("\n\n工作目录：{}\n输入附件：\n{paths}", root.display());
    if step.role == Some(StepRole::Review) {
        text.push('\n');
        text.push_str(&evidence(root, execution).await);
    }
    text
}

async fn evidence(root: &Path, execution: Option<&ChatMessage>) -> String {
    let mut files = Vec::new();
    if let Some(message) = execution {
        files.extend(message.attachments.iter().map(|a| a.file_path.clone()));
        files.extend(done_bundle::fallback_modified_files_from_events(
            &message.process_events,
            root,
        ));
    }
    let changes = if let Some(status) = git(
        root,
        &["status", "--short", "--untracked-files=all", "--", "."],
    )
    .await
    {
        let mut changes = format!(
            "工作区变更（可能含原有改动，请逐项核实归属）\n{}",
            excerpt(&status)
        );
        for (label, args) in [
            (
                "未暂存",
                vec![
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--stat",
                    "--patch",
                    "--",
                    ".",
                ],
            ),
            (
                "已暂存",
                vec![
                    "diff",
                    "--cached",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--stat",
                    "--patch",
                    "--",
                    ".",
                ],
            ),
        ] {
            let diff = git(root, &args)
                .await
                .unwrap_or_else(|| "读取失败，请直接检查工作区".into());
            if !diff.is_empty() {
                changes.push_str(&format!("\n{label} git diff\n{}", excerpt(&diff)));
            }
        }
        changes
    } else {
        format!(
            "无法读取 Git 变更，请核对真实文件。目录中的候选文件\n{}",
            done_bundle::list_workspace_files_for_review(root, 120).join("\n")
        )
    };
    files.sort();
    files.dedup();
    format!(
        "本次执行的产物和文件操作记录\n{}\n{changes}",
        files.join("\n")
    )
}

fn normalized(model: Option<&str>) -> Option<String> {
    let id = model?.trim().to_ascii_lowercase();
    if matches!(
        id.as_str(),
        "" | "未知" | "未提供" | "执行端未提供" | "unknown"
    ) {
        return None;
    }
    let base = id
        .rsplit_once('-')
        .filter(|(_, level)| PROTOCOL_EFFORTS.contains(level))
        .map_or(id.as_str(), |(base, _)| base);
    Some(base.to_owned())
}

fn independence(same_agent: bool, executor: Option<&str>, reviewer: Option<&str>) -> String {
    match (normalized(executor), normalized(reviewer)) {
        (Some(a), Some(b)) if a == b => "同模型复核".into(),
        (Some(_), Some(_)) if same_agent => format!(
            "同端不同模型审查（{} → {}）",
            executor.unwrap(),
            reviewer.unwrap()
        ),
        (Some(_), Some(_)) => "跨端独立审查".into(),
        _ if same_agent => "独立性待核实（同端，实际模型未提供）".into(),
        _ => "独立性待核实（实际模型：执行端未提供）".into(),
    }
}

// Only the reviewer's final standalone JSON is a decision. Mail keeps its legacy parser.
pub(super) fn verdict(output: &str) -> ReviewVerdictDetails {
    #[derive(serde::Deserialize)]
    struct Decision {
        verdict: String,
        reason: String,
    }
    let unclear = || ReviewVerdictDetails {
        verdict: "未明确",
        reason: "审查结论缺失、格式不完整或相互冲突，请核实后继续。".into(),
        raw_conclusion_line: "未明确".into(),
    };
    let mut fence: Option<&str> = None;
    let mut verdict = None;
    let mut decision = None;
    for line in output.lines().map(str::trim).filter(|l| !l.is_empty()) {
        decision = None;
        if let Some(marker) = fence {
            if line.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        if let Some(marker) = ["~~~", "```"].into_iter().find(|m| line.starts_with(m)) {
            fence = Some(marker);
            continue;
        }
        if !line.starts_with('{') || !line.contains("\"verdict\"") {
            // An explicit contrary conclusion cannot be cancelled by a trailing JSON line.
            let label = line.trim_start_matches(['#', '*', ' ', '-']);
            if ["审查结论", "独立审查结论", "最终结论", "结论"]
                .iter()
                .any(|k| {
                    label.strip_prefix(k).is_some_and(|rest| {
                        rest.trim_start_matches(['*', ' ']).starts_with(['：', ':'])
                    })
                })
            {
                let value = extract_review_conclusion(line);
                if value == "未明确" || verdict.is_some_and(|v| v != value) {
                    return unclear();
                }
                verdict = Some(value);
            }
            continue;
        }
        let Ok(d) = serde_json::from_str::<Decision>(line) else {
            return unclear();
        };
        let value = match d.verdict.trim() {
            "通过" => "通过",
            "不通过" => "不通过",
            _ => return unclear(),
        };
        if d.reason.trim().is_empty() || verdict.is_some_and(|v| v != value) {
            return unclear();
        }
        verdict = Some(value);
        decision = Some(ReviewVerdictDetails {
            verdict: value,
            raw_conclusion_line: line.into(),
            reason: d.reason,
        });
    }
    decision.unwrap_or_else(unclear)
}

pub(super) fn execution_message<'a>(
    messages: &'a [ChatMessage],
    tid: &str,
) -> Option<&'a ChatMessage> {
    messages.iter().rev().find(|m| {
        m.task_id.as_deref() == Some(tid)
            && m.turn_meta.as_ref().is_some_and(|t| {
                !t.superseded && t.role == "execute" && t.status.as_deref() == Some("completed")
            })
    })
}

pub(super) fn outcome(
    messages: &[ChatMessage],
    tid: &str,
    agent: AgentKind,
    actual: Option<&str>,
    output: &str,
) -> ReviewOutcome {
    let m = execution_message(messages, tid);
    let executor = m.and_then(|m| m.turn_meta.as_ref()?.reported_model.as_deref());
    let d = verdict(output);
    ReviewOutcome {
        verdict: d.verdict.into(),
        reason: d.reason,
        independence: independence(
            m.is_some_and(|m| m.sender == ChatSender::from(agent)),
            executor,
            actual,
        ),
    }
}

pub(super) fn metadata(p: &PausedTaskState, step: &TaskStep, status: &str) -> MessageTurnMeta {
    let grouped = p.task.mode != ExecutionMode::Serial;
    let original = p
        .task
        .steps
        .iter()
        .find(|s| s.index == step.index)
        .unwrap_or(step);
    MessageTurnMeta {
        loop_attempt: p.loop_attempt.clone(),
        step: step.index,
        role: if p.review_step_indices.contains(&step.index) {
            "review"
        } else {
            "execute"
        }
        .into(),
        requested: original.requested_effort().into(),
        mapped: step.effective_effort.clone(),
        model: original.model.clone().filter(|_| grouped),
        mode: grouped.then_some(p.task.mode),
        group: grouped.then(|| p.muse_msg_id.clone()),
        status: grouped.then(|| status.into()),
        ..Default::default()
    }
}

// A negative decision ends this assignment at a user-controlled checkpoint.
// No second execution is scheduled. Only an explicit takeover can claim it.
pub(super) fn pending_review(r: &mut TaskRecord, s: &Session, p: &PausedTaskState) -> bool {
    let Some(message) = s.messages.last() else {
        return false;
    };
    let Some(result) = message.turn_meta.as_ref().and_then(|m| m.review.as_ref()) else {
        return false;
    };
    if result.verdict == "通过" {
        return false;
    }
    let mut next = p.clone();
    if result.verdict == "不通过" {
        next.task.steps[0].instruction = format!(
            "{}\n\n上一轮审查未通过，请逐项修正以下意见并核对原产物。\n{}",
            p.task.description, message.content
        );
        next.failed_step_pos = 0;
        next.completed_outputs.clear();
    } else {
        next.failed_step_pos = 1;
        next.completed_outputs.retain(|o| !o.is_review_step);
    }
    next.failed_agent = next.task.steps[next.failed_step_pos].agent;
    next.pause_reason = PauseReason::StepBoundary;
    next.failure_reason = format!("审查{}，{}", result.verdict, result.reason);
    next.quota_wait = None;
    next.partial_progress_summary.clear();
    mobile::boundary(r, next);
    r.current_step = format!("审查{}，等待接手", result.verdict);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn explicit_roles_preserve_agent_order_and_six_requested_levels() {
        let caps = capabilities::default_capabilities();
        let resolver = turn::FieldDefaultsResolver(&caps);
        for (a, b) in [
            (AgentKind::Gpt, AgentKind::Gemini),
            (AgentKind::Gemini, AgentKind::Gpt),
            (AgentKind::Gpt, AgentKind::Gpt),
        ] {
            for (i, level) in PROTOCOL_EFFORTS.iter().enumerate() {
                let roles = serde_json::from_value(json!({
                    "execute":{"agent":a,"model":"first","effort":level},
                    "review":{"agent":b,"model":"second","effort":"high"}
                }))
                .unwrap();
                let pair = steps(&resolver, &roles, "请执行后审查");
                assert_eq!(pair[0].agent, a);
                assert_eq!(pair[1].agent, b);
                assert_eq!(pair[0].model.as_deref(), Some("first"));
                assert_eq!(pair[1].model.as_deref(), Some("second"));
                assert_eq!(pair[0].requested_effort(), *level);
                assert_eq!(pair[1].requested_effort(), "high");
                assert_eq!(
                    pair[0].effective_effort.as_deref().unwrap(),
                    router::resolve_dispatch_effort(a, Some("first"), level, &caps)
                );
                assert!(!is_review_step(&pair[0]) && is_review_step(&pair[1]));
                assert_eq!(promote(level), PROTOCOL_EFFORTS[(i + 1).min(4)]);
            }
        }
        assert_eq!(promote(suggested("解释用法")), "medium");
        assert_eq!(promote(suggested("修改这个文件")), "high");
        assert_eq!(promote(suggested("跨端并发回归")), "xhigh");
    }

    #[test]
    fn automatic_review_never_uses_ultra_on_sparse_models() {
        let mut caps = capabilities::default_capabilities();
        let cap = caps.iter_mut().find(|c| c.agent == AgentKind::Gpt).unwrap();
        cap.model_efforts
            .insert("sparse".into(), vec!["high".into(), "ultra".into()]);
        let roles = serde_json::from_value(json!({
            "execute":{"agent":"Gpt","effort":"xhigh"},
            "review":{"agent":"Gpt","model":"sparse"}
        }))
        .unwrap();
        let pair = steps(&turn::FieldDefaultsResolver(&caps), &roles, "修复并发问题");
        assert_eq!(pair[1].requested_effort(), "max");
        assert_eq!(pair[1].effective_effort.as_deref(), Some("high"));
    }

    #[test]
    fn review_independence_depends_only_on_final_reported_models() {
        assert_eq!(
            independence(false, Some(" ABC-high "), Some("abc-max")),
            "同模型复核"
        );
        assert_eq!(
            independence(true, Some("abc"), Some("def")),
            "同端不同模型审查（abc → def）"
        );
        assert_eq!(
            independence(false, Some("abc"), Some("def")),
            "跨端独立审查"
        );
        assert!(independence(true, None, Some("abc")).contains("同端，实际模型未提供"));
        assert!(independence(false, Some("执行端未提供"), Some("abc")).contains("待核实"));
    }

    #[test]
    fn only_unambiguous_review_final_with_reason_counts() {
        let pass = r#"{"verdict":"通过","reason":"已读文件并运行测试"}"#;
        let fail = r#"{"verdict":"不通过","reason":"漏测边界"}"#;
        assert_eq!(verdict(pass).verdict, "通过");
        assert_eq!(verdict(fail).reason, "漏测边界");
        for text in [
            format!("```json\n{pass}\n```"),
            format!("{fail}\n{pass}"),
            format!("**审查结论：不通过**\n{pass}"),
            format!("{pass}\n未完成审查"),
            "审查通过".to_string(),
            r#"{"verdict":"通过"}"#.into(),
            r#"{"verdict":"通过","reason":""}"#.into(),
        ] {
            assert_eq!(verdict(&text).verdict, "未明确", "{text}");
        }
    }

    #[tokio::test]
    async fn review_prompt_preserves_original_goal_files_and_full_execution() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut task = overhaul_tests::paused_record().paused_state.unwrap().task;
        task.mode = ExecutionMode::Collab;
        task.description = "请核对双端的协作与并行".into();
        let caps = capabilities::default_capabilities();
        let roles = serde_json::from_value(json!({
            "execute":{"agent":"Gemini","effort":"high"},
            "review":{"agent":"Gpt","effort":"ultra"}
        }))
        .unwrap();
        task.steps = steps(
            &turn::FieldDefaultsResolver(&caps),
            &roles,
            &task.description,
        );
        let file = root.join("src-tauri/src/runner/collaboration.rs");
        let before = fs::read(&file).unwrap();
        let execution: ChatMessage = serde_json::from_value(json!({
            "id":"execution","sender":"Gemini","timestamp":"now","task_id":task.task_id,
            "content":"执行者自称通过","turn_meta":{"role":"execute","status":"completed"},
            "attachments":[],"is_status":false,"process_events":[{
                "id":"edit","kind":"FileOp","title":"Edited collaboration.rs",
                "detail":format!("[update] {}",file.display()),"timestamp":"now","status":"Done"
            }]
        }))
        .unwrap();
        let input = root.join("AGENTS.md");
        let inputs = [serde_json::from_value(json!({
            "id":"file","file_path":input,"file_name":"AGENTS.md","mime_type":"text/plain","size_bytes":1,"is_image":false
        })).unwrap()];
        let output = format!("执行全文开始{}执行全文结束", "自查记录".repeat(4000));
        let outputs = [(1, AgentKind::Gemini, output.clone())];
        for step in &task.steps {
            let review = step.role == Some(StepRole::Review);
            let context = role_context(root, &inputs, step, Some(&execution)).await;
            let raw = agent::build_raw_prompt(&task, step, &outputs, true);
            let prompt = agent::compose_prompt_with_context(&context, &raw, "");
            assert!(prompt.contains(&task.description) && !raw.contains(&task.task_id));
            assert!(prompt.contains(&input.display().to_string()));
            assert_eq!(prompt.contains(&output), review);
            assert_eq!(prompt.contains(&file.display().to_string()), review);
            assert_eq!(prompt.contains("亲自读取"), review);
            assert_eq!(prompt.contains("独立运行相关测试"), review);
            assert_eq!(
                prompt.contains(agent::ULTRA_SUBAGENT_BAN_NOTICE),
                step.is_ultra_effort()
            );
        }
        assert_eq!(fs::read(file).unwrap(), before);
    }

    #[tokio::test]
    async fn workspace_evidence_reads_real_files_and_git_stat() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        assert!(root.join("AGENTS.md").is_file());
        let text = evidence(root, None).await;
        assert!(text.contains("工作区变更"));
        let files = evidence(&root.join("src-tauri/src/runner"), None).await;
        assert!(files.contains("工作区变更") || files.contains("collaboration.rs"));
        if git(
            root,
            &["diff", "--name-only", "--", "src-tauri/src/runner.rs"],
        )
        .await
        .is_some_and(|v| !v.trim().is_empty())
        {
            assert!(text.contains("git diff") && text.contains("runner.rs"));
        }
    }
}
