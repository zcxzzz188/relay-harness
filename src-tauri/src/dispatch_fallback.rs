use std::future::Future;
#[cfg(test)]
use serde_json::Value;

use crate::models::{
    DispatchTask, EffortLevel, ExecutionMode, MessageSendMode, ReturnFilesSpec,
    SemanticRouterConfig, TaskStep,
};
use crate::parser::{self, ParsedStepAgent};
use crate::router;
use crate::semantic_router;

pub const DISPATCH_FALLBACK_TIMEOUT_SECS: u64 = 45;
pub const FALLBACK_SESSION_NOTICE: &str = "（已使用邮件语义理解）";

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
        if self.model_name.is_empty() {
            return vec![format!("[邮件推断] 本地识别，{}", self.validation_result)];
        }
        let mut lines = vec![
            format!("[解析兜底] 邮件语义理解（请求模型：{}）", self.model_name),
            format!("[解析兜底] 解析背景：{}", self.rule_error),
        ];
        lines.push(format!(
            "[解析兜底] finish_reason={}",
            self.finish_reason.as_deref().unwrap_or("unknown")
        ));
        if let Some(ref js) = self.json_summary {
            lines.push(format!("[解析兜底] 调用记录：{}", js));
        } else {
            lines.push("[解析兜底] 模型返回 JSON 摘要：（无有效 JSON）".to_string());
        }
        lines.push(format!("[解析兜底] 验证结果：{}", self.validation_result));
        lines
    }
}
pub fn resolve_fallback_model(_sr: &SemanticRouterConfig) -> String {
    semantic_router::SEMANTIC_MODEL.to_owned()
}

pub async fn call_gemini_fallback_raw(
    sys_prompt: &str,
    user_prompt: &str,
) -> Result<semantic_router::SemanticOutput, String> {
    semantic_router::call_gemini(sys_prompt, user_prompt, DISPATCH_FALLBACK_TIMEOUT_SECS).await
}
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) enum MailStatus {
    PendingQueued,
    Suspended,
    Paused,
    Running,
    Completed,
    Interrupted,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct MailState {
    pub status: MailStatus,
    pub has_return_files: bool,
    pub id: String,
    pub paused_step: Option<usize>,
    pub agent: Option<String>,
}
use crate::mail::{FailedDispatchEmail as Source, RoutedDispatchEmail};
use crate::models::AgentKind;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SemanticMode {
    Online,
    Disabled,
    #[cfg(test)]
    Unavailable,
}
impl SemanticMode {
    pub fn select(enabled: bool) -> Self {
        if !enabled {
            Self::Disabled
        } else {
            Self::Online
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MailBusinessAction {
    Dispatch,
    Followup,
    Takeover,
}
#[derive(Debug, Clone, Default, serde::Serialize)]
pub(crate) struct TakeoverRequest {
    pub step_index: Option<usize>,
    pub agent: Option<AgentKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
}
#[derive(Debug, Clone)]
pub(crate) struct MailExecutionRequest {
    pub sender: String,
    pub title: Option<String>,
    pub unnumbered: bool,
    pub max_rounds: Option<u8>,
    pub action: MailBusinessAction,
    pub task: DispatchTask,
    pub takeover_request: Option<TakeoverRequest>,
    pub chain_seen_ids: Vec<String>,
    pub fallback_audit: Option<FallbackAudit>,
    pub independent_steps: bool,
}
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub(crate) enum Slot {
    TaskId,
    TakeoverStep,
    File(usize),
    Steps,
    StepSlot(usize),
    Field(String),
    Retry,
}
#[derive(Debug, Clone)]
pub(crate) enum DraftStep {
    Ready(TaskStep),
    Missing(String),
}
#[derive(Debug, Clone)]
pub(crate) struct Draft {
    pub chain_key: String,
    pub source: Source,
    pub request: MailExecutionRequest,
    pub pending_slot: Option<Slot>,
    pub files: Vec<String>,
    pub step_slots: Vec<DraftStep>,
    pub pending_issues: Vec<(Slot, String)>,
}
impl Draft {
    pub(crate) fn unresolved(source: Source) -> Self {
        let task = semantic::empty(&source);
        Self::explicit(source, task)
    }
    pub fn explicit(source: Source, mut task: DispatchTask) -> Self {
        let takeover_request = task.takeover.take().map(|v| TakeoverRequest {
            step_index: Some(v.step_index),
            agent: v.agent,
            model: v.model,
            effort: v.effort,
        });
        let action = if takeover_request.is_some() {
            MailBusinessAction::Takeover
        } else {
            MailBusinessAction::Dispatch
        };
        let files = match &task.return_files {
            Some(ReturnFilesSpec::Explicit(v)) => v.clone(),
            _ => vec![],
        };
        let request = MailExecutionRequest {
            sender: source.sender.clone(),
            title: None,
            unnumbered: crate::mail::unnumbered_dispatch(&source.subject),
            max_rounds: None,
            task,
            action,
            takeover_request,
            independent_steps: true,
            chain_seen_ids: ids(&source),
            fallback_audit: None,
        };
        Self {
            chain_key: source.email_id.clone(),
            step_slots: request
                .task
                .steps
                .iter()
                .cloned()
                .map(DraftStep::Ready)
                .collect(),
            source,
            request,
            pending_slot: None,
            files,
            pending_issues: vec![],
        }
    }
}
pub(crate) fn ids(m: &Source) -> Vec<String> {
    let mut v = vec![m.email_id.clone()];
    if m.uid_key != m.email_id {
        v.push(m.uid_key.clone())
    }
    v.extend(m.supplemented_ids.iter().cloned());
    v
}
pub(crate) enum Outcome {
    Work(Draft),
    Notify(Option<FallbackAudit>),
    TechnicalUnavailable(String),
}
impl Outcome {
    pub(crate) fn audit(&self) -> Option<&FallbackAudit> {
        match self {
            Self::Work(d) => d.request.fallback_audit.as_ref(),
            Self::Notify(audit) => audit.as_ref(),
            Self::TechnicalUnavailable(_) => None,
        }
    }
}
pub(crate) struct Interpretation {
    pub cancel: bool,
    pub outcome: Outcome,
}

pub(crate) struct MailDispatchCoordinator;
impl MailDispatchCoordinator {
    pub async fn interpret<F, Fut>(
        route: RoutedDispatchEmail,
        prior: Option<&Draft>,
        states: &[MailState],
        model: &str,
        mode: SemanticMode,
        invoke: F,
    ) -> Interpretation
    where
        F: FnMut(String, String) -> Fut,
        Fut: Future<Output = Result<semantic_router::SemanticOutput, String>>,
    {
        let local = Self::local(route.clone(), prior, states, mode);
        if mode != SemanticMode::Online || !matches!(local.outcome, Outcome::TechnicalUnavailable(_)) {
            return local;
        }
        let mail = match route {
            RoutedDispatchEmail::Incoming(mail) | RoutedDispatchEmail::FastControl { mail, .. } => mail,
            _ => return local,
        };
        let result = semantic::online(mail.clone(), prior, states, model, invoke).await;
        if matches!(result.outcome, Outcome::TechnicalUnavailable(_)) {
            let fallback = semantic::parse_offline_explicit(mail, prior, mode, states);
            if !matches!(fallback.outcome, Outcome::TechnicalUnavailable(_)) {
                return fallback;
            }
        }
        result
    }

    pub(crate) fn local(route: RoutedDispatchEmail, prior: Option<&Draft>, states: &[MailState], mode: SemanticMode) -> Interpretation {
        let protocol = matches!(route, RoutedDispatchEmail::Protocol(_));
        let mail = match route {
            RoutedDispatchEmail::FastControl { task, mail } if prior.is_none() => {
                return Interpretation {
                    cancel: false,
                    outcome: Outcome::Work(Draft::explicit(mail, task)),
                }
            }
            RoutedDispatchEmail::Ignored { .. } => {
                return Interpretation {
                    cancel: false,
                    outcome: Outcome::Notify(None),
                }
            }
            RoutedDispatchEmail::Protocol(mail) | RoutedDispatchEmail::Incoming(mail) | RoutedDispatchEmail::FastControl { mail, .. } => {
                mail
            }
        };
        if mail.uncertain_origin {
            return Interpretation { cancel: false, outcome: Outcome::Work(Draft::unresolved(mail)) };
        }
        if mail.quotes.is_empty() {
            if let Some(d) = mode_line::parse(&mail, prior) {
                return Interpretation { cancel: false, outcome: Outcome::Work(d) };
            }
        }
        if protocol {
            let draft = match parser::parse_dispatch_body(
                &mail.raw_body, Some(&mail.task_id), mail.reply_to.as_deref(), &mail.email_id,
            ) {
                Ok(mut task) => {
                    task.raw_attachments = mail.raw_attachments.clone();
                    Draft::explicit(mail, task)
                }
                Err(error) => {
                    let mut d = Draft::unresolved(mail);
                    d.request.task.task_id = d.source.task_id.clone();
                    d.source.error = error;
                    d.pending_slot = Some(Slot::Retry);
                    d
                }
            };
            return Interpretation { cancel: false, outcome: Outcome::Work(draft) };
        }
        if mode == SemanticMode::Online && prior.is_some() && matches!(mail.raw_body.trim().trim_end_matches('。'), "撤回" | "撤回待补稿" | "撤回原稿" | "取消待补稿") {
            return Interpretation { cancel: true, outcome: Outcome::Notify(None) };
        }
        semantic::parse_offline_explicit(mail, prior, mode, states)
    }
}
#[cfg(test)]
mod coordinator_tests;
mod semantic;
mod mode_line;
pub(crate) use mode_line::has_mode_goal;
