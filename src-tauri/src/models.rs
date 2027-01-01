use std::collections::HashMap;
use serde::{Deserialize, Serialize};

pub const DEFAULT_GPT_MODEL: &str = "gpt-6.3-astra";
pub const PROTOCOL_EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];
pub const GMAIL_IMAP_HOST: &str = "imap.gmail.com";
pub const GMAIL_IMAP_PORT: u16 = 993;
pub const GMAIL_SMTP_HOST: &str = "smtp.gmail.com";
pub const GMAIL_SMTP_PORT: u16 = 587;
pub const GMAIL_SMTP_IMPLICIT_PORT: u16 = 465;
pub const DEEPSEEK_ANTHROPIC_BASE_URL: &str = "https://api.deepseek.com/anthropic";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionMode {
    Serial,
    Collab,
    Loop,
    Parallel,
    Custom,
}

impl ExecutionMode {
    pub fn paired(self) -> bool { matches!(self, Self::Collab | Self::Loop) }

    pub fn as_zh(&self) -> &'static str {
        match self {
            ExecutionMode::Serial => "串行",
            ExecutionMode::Collab => "协作",
            ExecutionMode::Loop => "循环",
            ExecutionMode::Parallel => "并发",
            ExecutionMode::Custom => "自定义",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentKind {
    Gemini,
    Gpt,
    DeepSeek,
}

impl AgentKind {
    // Keep DeepSeek deserializable for historical transcripts and configuration.
    pub fn executable(self) -> bool {
        matches!(self, Self::Gemini | Self::Gpt)
    }

    pub fn all() -> Vec<AgentKind> {
        vec![AgentKind::Gemini, AgentKind::Gpt]
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            AgentKind::Gemini => "Gemini",
            AgentKind::Gpt => "GPT",
            AgentKind::DeepSeek => "DeepSeek",
        }
    }

    pub fn key_name(&self) -> &'static str {
        match self {
            AgentKind::Gemini => "Gemini",
            AgentKind::Gpt => "Gpt",
            AgentKind::DeepSeek => "DeepSeek",
        }
    }

    pub fn cli_name(&self) -> &'static str {
        match self {
            AgentKind::Gemini => "agy",
            AgentKind::Gpt => "codex",
            AgentKind::DeepSeek => "claude",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EffortLevel {
    Ultra,
    Max,
    XHigh,
    High,
    Medium,
    Low,
}

impl EffortLevel {
    pub fn from_protocol(raw: &str) -> Self {
        match raw {
            "low" => Self::Low,
            "high" => Self::High,
            "xhigh" => Self::XHigh,
            "max" => Self::Max,
            "ultra" => Self::Ultra,
            _ => Self::Medium,
        }
    }

    pub fn as_cli_str(&self) -> &'static str {
        match self {
            EffortLevel::XHigh => "xhigh",
            EffortLevel::Max => "max",
            EffortLevel::Ultra => "ultra",
            EffortLevel::High => "high",
            EffortLevel::Medium => "medium",
            EffortLevel::Low => "low",
        }
    }

    pub fn as_zh(&self) -> &'static str {
        match self {
            EffortLevel::XHigh => "xhigh",
            EffortLevel::Max => "max",
            EffortLevel::Ultra => "ultra",
            EffortLevel::High => "高",
            EffortLevel::Medium => "中",
            EffortLevel::Low => "低",
        }
    }

    pub fn default_deepseek_model(&self) -> &'static str {
        // Legacy deepseek-chat / deepseek-reasoner retired; default to deepseek-v4-pro
        "deepseek-v4-pro"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepRole {
    Execute,
    Review,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<StepRole>,
    pub index: usize,
    pub agent: AgentKind,
    pub instruction: String,
    pub model: Option<String>,
    pub effort: EffortLevel,
    #[serde(default)]
    pub effective_effort: Option<String>,
    #[serde(default)]
    pub auto_routed: bool,
    /// Preserves explicit model string from DISPATCH (if any) so session-aware re-routing can honor it.
    #[serde(default)]
    pub explicit_model: Option<String>,
    /// Preserves the exact named effort from DISPATCH, independent of capability mapping.
    #[serde(default)]
    pub explicit_effort: Option<String>,
}

impl TaskStep {
    pub(crate) fn requested_effort(&self) -> &str {
        self.explicit_effort.as_deref().unwrap_or_else(|| self.effort.as_cli_str())
    }

    /// Returns true when the resolved reasoning effort for this step is `ultra`.
    pub fn is_ultra_effort(&self) -> bool {
        self.effective_effort
            .as_deref()
            .unwrap_or_else(|| self.effort.as_cli_str())
            .trim()
            .eq_ignore_ascii_case("ultra")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReturnFilesSpec {
    /// Explicit file path list (absolute or relative to the session workdir).
    Explicit(Vec<String>),
    /// `审查所需`: let GPT review step choose the files needed for review.
    ReviewNeeded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneEmailAttachment {
    pub file_name: String,
    pub file_path: String,
    pub mime_type: String,
    pub size_bytes: u64,
    /// True for generated temporary zip bundles cleaned up after DONE email is sent.
    #[serde(default)]
    pub is_temp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingEmailAttachment {
    pub source_email_id: String,
    pub part_index: usize,
    pub file_name: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDispatchAttachment {
    pub original_name: String,
    pub saved_name: String,
    pub saved_path: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub renamed_for_safety: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageSendMode {
    #[default]
    Auto,
    Queue,
    Immediate,
}

impl MessageSendMode {
    pub fn as_zh(self) -> &'static str {
        match self {
            Self::Auto => "自动恢复/排队",
            Self::Queue => "排队",
            Self::Immediate => "立即执行",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailTakeover {
    pub step_index: usize,
    pub agent: Option<AgentKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchTask {
    pub task_id: String,
    pub description: String,
    pub mode: ExecutionMode,
    pub steps: Vec<TaskStep>,
    pub requirements: String,
    pub expected_return: String,
    pub checkpoints: String,
    pub reply_to: String,
    pub email_id: String,
    /// Optional `会话` field from DISPATCH email (matched by session title).
    #[serde(default)]
    pub session_name: Option<String>,
    /// Optional `项目` field from DISPATCH email (matched by exact project name for new sessions).
    #[serde(default)]
    pub project_name: Option<String>,
    /// Optional `准入` field from DISPATCH email (only used when creating a new session).
    #[serde(default)]
    pub allowed_agents: Option<Vec<AgentKind>>,
    /// Optional `返回文件` field from DISPATCH email (explicit paths or `审查所需`).
    #[serde(default)]
    pub return_files: Option<ReturnFilesSpec>,
    /// On explicit takeover or ordinary follow-up, omitted files inherit and "无" clears.
    #[serde(default)]
    pub clear_return_files: bool,
    /// Transient raw MIME attachments extracted from DISPATCH email before saving to disk (never persisted).
    #[serde(skip)]
    pub raw_attachments: Vec<IncomingEmailAttachment>,
    /// Saved DISPATCH attachments (persisted so agent prompts, takeovers, and DONE notes preserve paths).
    #[serde(default)]
    pub dispatch_attachments: Vec<SavedDispatchAttachment>,
    /// Non-blocking notes about DISPATCH attachments (e.g. 20 MB cap overflow, `.txt` safety rename).
    #[serde(default)]
    pub dispatch_attachment_notes: Vec<String>,
    /// Total count of incoming DISPATCH attachments received in the email (saved + skipped).
    #[serde(default)]
    pub dispatch_attachment_total_count: usize,
    #[serde(default)]
    pub send_mode: MessageSendMode,
    #[serde(default)]
    pub takeover: Option<EmailTakeover>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Pending,
    Running,
    Paused,
    Interrupted,
    RetryingSend,
    SendFailed,
    Completed,
}

impl TaskStatus {
    pub fn as_zh(&self) -> &'static str {
        match self {
            TaskStatus::Pending => "等待",
            TaskStatus::Running => "执行中",
            TaskStatus::Paused => "已暂停",
            TaskStatus::Interrupted => "用户中断",
            TaskStatus::RetryingSend => "等待重试",
            TaskStatus::SendFailed => "发信失败",
            TaskStatus::Completed => "已完成",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletedStepOutput {
    pub step_index: usize,
    pub agent: AgentKind,
    pub output: String,
    #[serde(default)]
    pub is_review_step: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub enum PauseReason {
    StepFailed,
    ManualStop,
    StepBoundary,
    RecoveryInterrupted,
    PendingNextRound,
    UnclearVerdict,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PausedTaskState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) loop_attempt: Option<crate::runner::loop_mode::Attempt>,
    #[serde(default)]
    pub pause_reason: PauseReason,
    pub task: DispatchTask,
    pub session_id: String,
    pub session_title: String,
    #[serde(default)]
    pub project_note: Option<String>,
    #[serde(default)]
    pub muse_msg_id: String,
    /// 0-based index into `task.steps` of the step that failed and awaits takeover.
    pub failed_step_pos: usize,
    pub failed_agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_wait: Option<crate::quota::QuotaWait>,
    pub failure_reason: String,
    #[serde(default)]
    pub completed_outputs: Vec<CompletedStepOutput>,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub collected_events: Vec<ProcessEvent>,
    /// Original 1-based `step.index` values that are dedicated review steps.
    #[serde(default)]
    pub review_step_indices: Vec<usize>,
    /// Summary of observed work done by the failed agent before failing (file edits / commands).
    #[serde(default)]
    pub partial_progress_summary: Vec<String>,
}

pub const DEFAULT_CONTEXT_MAX_MESSAGES: usize = 100;
pub const DEFAULT_CONTEXT_MAX_KB: usize = 200;
pub const MAX_CONTEXT_HARD_CAP_KB: usize = 300;
pub const MIN_CONTEXT_MAX_MESSAGES: usize = 10;
pub const MAX_CONTEXT_MAX_MESSAGES: usize = 1000;
pub const MIN_CONTEXT_MAX_KB: usize = 16;
pub const DEFAULT_CONTEXT_QUOTA_PERCENT: usize = 50;
pub const MIN_CONTEXT_QUOTA_PERCENT: usize = 5;
pub const MAX_CONTEXT_QUOTA_PERCENT: usize = 90;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDoneEmail {
    pub reply_to: String,
    pub subject: String,
    pub body: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub review_conclusion: String,
    #[serde(default)]
    pub has_gpt_review: bool,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub attachments: Vec<DoneEmailAttachment>,
    /// Optional final TaskStatus once DONE is sent (defaults to Completed; Interrupted for user-interrupted tasks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_status: Option<TaskStatus>,
    /// Deterministic Message-ID for SMTP deduplication and IMAP Sent-folder delivery checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// True if sending failed with a permanent SMTP 5xx rejection (must not auto-spam on restart).
    #[serde(default)]
    pub permanent_failure: bool,
    #[serde(default)]
    pub dispatch_email_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneSentRecord {
    pub task_id: String,
    pub subject: String,
    pub sent_at: String,
    pub via: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default)]
    pub dispatch_email_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewVerdictRecord {
    pub task_id: String,
    pub session_id: String,
    pub step_index: usize,
    /// Strictly one of "通过" | "不通过" | "未明确".
    pub verdict: String,
    pub reviewer_agent: String,
    pub reviewed_at: String,
    pub raw_conclusion_line: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatSender {
    Me,
    Muse,
    Gemini,
    Gpt,
    DeepSeek,
}

impl ChatSender {
    pub fn display_name(&self) -> &'static str {
        match self {
            ChatSender::Me => "我",
            ChatSender::Muse => "Muse",
            ChatSender::Gemini => "Gemini",
            ChatSender::Gpt => "GPT",
            ChatSender::DeepSeek => "DeepSeek",
        }
    }
}

impl From<AgentKind> for ChatSender {
    fn from(kind: AgentKind) -> Self {
        match kind {
            AgentKind::Gemini => ChatSender::Gemini,
            AgentKind::Gpt => ChatSender::Gpt,
            AgentKind::DeepSeek => ChatSender::DeepSeek,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: String,
    pub file_name: String,
    pub file_path: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub is_image: bool,
    /// Original paths / file:// URLs matched in agent reply text (used by UI to hide redundant markdown image lines).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentUpload {
    pub file_name: String,
    pub mime_type: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionMode {
    FullControl,
    AskApproval,
}

impl Default for PermissionMode {
    fn default() -> Self {
        PermissionMode::FullControl
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessEventKind {
    Thinking,
    Command,
    FileOp,
    ToolCall,
    Watchdog,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessEventStatus {
    Running,
    Done,
    Error,
    Denied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThoughtSource {
    NativeThought,
    OfficialSummary,
    Commentary,
    UsageNotice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_source: Option<ThoughtSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_line: Option<String>,
    pub id: String,
    pub kind: ProcessEventKind,
    /// Human-readable one-line summary (never raw JSON).
    pub title: String,
    /// Optional detailed body (full thinking content, command + output summary, path, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub status: ProcessEventStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub timestamp: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub request_id: String,
    pub run_id: String,
    pub session_id: String,
    pub agent: AgentKind,
    pub tool_name: String,
    pub summary: String,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveBatchTarget {
    pub id: String,
    pub revision: String,
    pub expected: usize,
    pub live_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextUsageAccuracy {
    ExactOfficial,
    UsageOnlyNoLimit,
    EstimatedOfficial,
    EstimatedLocal,
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextUsageBreakdown {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_total_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsageSnapshot {
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(default)]
    pub isolated: bool,
    pub accuracy: ContextUsageAccuracy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<ContextUsageBreakdown>,
    pub source: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale_from_previous_turn: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveStepRun {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<ContextUsageSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_meta: Option<MessageTurnMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<LiveBatchTarget>,
    pub run_id: String,
    pub session_id: String,
    pub task_id: String,
    pub step_index: usize,
    pub agent: AgentKind,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    pub label: String,
    pub elapsed_secs: u64,
    #[serde(default)]
    pub events: Vec<ProcessEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_approval: Option<PendingApproval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub path: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewOutcome {
    pub verdict: String,
    pub reason: String,
    pub independence: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MessageTurnMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<ContextUsageSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) loop_attempt: Option<crate::runner::loop_mode::Attempt>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub superseded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<ExecutionMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub step: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_steps: Option<usize>,
    pub role: String,
    pub requested: String,
    pub mapped: Option<String>,
}

impl MessageTurnMeta {
    pub(crate) fn completed_review(&self) -> Option<&ReviewOutcome> {
        self.review.as_ref().filter(|r| self.mode == Some(ExecutionMode::Collab)
            && !self.superseded && matches!(r.verdict.as_str(), "通过" | "不通过"))
    }
}

impl ReviewOutcome {
    pub(crate) fn completion_label(&self) -> String {
        format!("已完成（审查{}）", self.verdict)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_meta: Option<MessageTurnMeta>,
    pub id: String,
    pub sender: ChatSender,
    pub content: String,
    pub timestamp: String,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    /// True for transient execution status lines (e.g. "开始执行第 1 步（执行中…）"), excluded from shared context.
    #[serde(default)]
    pub is_status: bool,
    /// Persisted structured process events (thinking, commands, file ops, tool calls) attached to completed agent replies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub process_events: Vec<ProcessEvent>,
    /// Total elapsed execution time in seconds for this agent reply (if applicable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_duration_secs: Option<u64>,
    /// True while this message is waiting in the per-session FIFO queue before execution starts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_queued: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentNativeSession {
    pub session_id: String,
    #[serde(default)]
    pub last_synced_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_model: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub used_fallback_model: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum MailNoticeKind { Clarify, Rejected }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailNotice {
    pub id: String,
    pub chain_key: String,
    pub session_id: String,
    pub message_id: String,
    pub task_label: String,
    pub kind: MailNoticeKind,
    pub summary: String,
    pub token: String,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    /// Generated from the unabridged source before the desktop title is shortened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile_title: Option<String>,
    pub allowed_agents: Vec<AgentKind>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    /// AgentKind::key_name() -> native CLI session state for resuming without re-sending full history
    #[serde(default)]
    pub native_sessions: HashMap<String, AgentNativeSession>,
    #[serde(default)]
    pub last_execution: Option<String>,
    /// Runtime-only count of active tasks running inside this session
    #[serde(default)]
    pub running_count: usize,
    /// Runtime-only count of tasks/messages queued behind the currently running step
    #[serde(default)]
    pub queued_count: usize,
    /// Optional project ID this session belongs to (None = uncategorized session list).
    #[serde(default)]
    pub project_id: Option<String>,
}

impl Session {
    // The reply and its native binding are committed together. Project the resident
    // map from this durable copy so an isolated reply can never replace its owner.
    pub fn context_usage(&self) -> HashMap<String, ContextUsageSnapshot> {
        let mut result = HashMap::new();
        for agent in self.allowed_agents.iter().copied().filter(|a| a.executable()) {
            let Some((msg, usage)) = self.messages.iter().rev().find_map(|m| {
                let meta = m.turn_meta.as_ref()?;
                let usage = meta.context_usage.as_ref()?;
                (!usage.isolated && !meta.superseded && usage.agent == agent
                    && m.sender == ChatSender::from(agent)).then_some((m, usage))
            }) else { continue };
            if usage.stale_from_previous_turn { continue; }
            if usage.accuracy != ContextUsageAccuracy::Unknown && !self.native_sessions.get(agent.key_name())
                .is_some_and(|native| native.last_synced_message_id.as_ref() == Some(&msg.id)
                    && usage.native_session_id.as_ref() == Some(&native.session_id))
            {
                continue;
            }
            result.insert(agent.key_name().into(), usage.clone());
        }
        result
    }

    pub fn invalidate_context(&mut self, agent: AgentKind) {
        if let Some(previous) = self.messages.iter_mut().rev()
            .filter_map(|m| m.turn_meta.as_mut()?.context_usage.as_mut())
            .find(|u| u.agent == agent && !u.isolated)
        {
            previous.stale_from_previous_turn = true;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) loop_state: Option<crate::runner::loop_mode::LoopState>,
    #[serde(default)]
    pub delivered_attachments: Vec<SavedDispatchAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) batches: Vec<crate::mobile_access::tasks::Batch>,
    // Older records have no batch control to invalidate a prior takeover dialog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) legacy_generation: Option<u64>,
    pub task_id: String,
    pub description: String,
    pub mode: ExecutionMode,
    pub status: TaskStatus,
    pub current_step: String,
    pub logs: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub pending_done: Option<PendingDoneEmail>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_state: Option<PausedTaskState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<String>,
    #[serde(default)]
    pub gmail_account: String,
    #[serde(default)]
    pub done_recipients: Option<Vec<String>>,
    #[serde(default)]
    pub gmail_app_password: String,
    #[serde(default)]
    pub deepseek_api_key: String,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default = "default_context_max_messages")]
    pub context_max_messages: usize,
    #[serde(default = "default_context_max_kb")]
    pub context_max_kb: usize,
    #[serde(default = "default_context_quota_percent")]
    pub context_quota_percent: usize,
}

fn default_poll_interval() -> u64 {
    30
}

pub fn default_context_max_messages() -> usize {
    DEFAULT_CONTEXT_MAX_MESSAGES
}

pub fn default_context_max_kb() -> usize {
    DEFAULT_CONTEXT_MAX_KB
}

pub fn default_context_quota_percent() -> usize {
    DEFAULT_CONTEXT_QUOTA_PERCENT
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            attachments_dir: None,
            cache_dir: None,
            gmail_account: String::new(),
            done_recipients: None,
            gmail_app_password: String::new(),
            deepseek_api_key: String::new(),
            poll_interval_secs: default_poll_interval(),
            permission_mode: PermissionMode::FullControl,
            context_max_messages: default_context_max_messages(),
            context_max_kb: default_context_max_kb(),
            context_quota_percent: default_context_quota_percent(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentCapability {
    pub agent: AgentKind,
    pub name: String,
    pub models: Vec<String>,
    /// Union of all supported reasoning effort levels for this agent (lowest -> highest).
    pub efforts: Vec<String>,
    /// Per-model supported effort levels (when available from live query).
    #[serde(default)]
    pub model_efforts: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub model_default_efforts: HashMap<String, String>,
    /// Optional per-model context window size in tokens (when available from live query or cache).
    #[serde(default)]
    pub model_context_windows: HashMap<String, usize>,
    pub queried_live: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSelection {
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleDefaults {
    pub execute: Option<RoleSelection>,
    pub review: Option<RoleSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentModelSelection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_defaults: Option<RoleDefaults>,
    pub model: String,
    pub effort: String,
    #[serde(default)]
    pub available_efforts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticRouterConfig {
    #[serde(default = "default_semantic_router_enabled")]
    pub enabled: bool,
    #[serde(default = "default_semantic_router_agent")]
    pub agent: String,
    #[serde(default = "default_semantic_router_model")]
    pub model: String,
}

fn default_semantic_router_enabled() -> bool {
    true
}

fn default_semantic_router_agent() -> String {
    "DeepSeek".to_string()
}

fn default_semantic_router_model() -> String {
    "deepseek-flash".to_string()
}

impl Default for SemanticRouterConfig {
    fn default() -> Self {
        Self {
            enabled: default_semantic_router_enabled(),
            agent: default_semantic_router_agent(),
            model: default_semantic_router_model(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSettingsPayload {
    pub revision: String,
    pub capabilities: Vec<AgentCapability>,
    /// agent name ("Gemini" | "DeepSeek" | "GPT") -> { model, effort, available_efforts }
    pub selections: HashMap<String, AgentModelSelection>,
    #[serde(default)]
    pub semantic_router: SemanticRouterConfig,
    #[serde(default = "default_watchdog_enabled")]
    pub watchdog_enabled: bool,
    #[serde(default = "default_llm_parser_fallback_enabled")]
    pub llm_parser_fallback_enabled: bool,
    pub roles_file_path: String,
}

pub fn default_watchdog_enabled() -> bool {
    true
}

pub fn default_llm_parser_fallback_enabled() -> bool {
    false
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveModelResult {
    pub payload: ModelSettingsPayload,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageResult {
    pub session_id: String,
    pub snapshot: AppSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_status: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub context_usage: HashMap<String, ContextUsageSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) active_loop: Option<crate::runner::loop_mode::LoopSummary>,
    #[serde(default)]
    pub search_aliases: Vec<String>,
    #[serde(skip)]
    pub mobile_title: Option<String>,
    #[serde(skip)]
    pub mobile_alias: Option<String>,
    pub id: String,
    pub title: String,
    pub allowed_agents: Vec<AgentKind>,
    pub updated_at: String,
    pub last_execution: Option<String>,
    pub running_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_key: Option<String>,
    pub queued_count: usize,
    pub project_id: Option<String>,
    pub message_count: usize,
    pub message_edits: u64,
}

impl SessionSummary {
    pub fn new(s: &Session, running_count: usize, queued_count: usize, message_edits: u64) -> Self {
        Self {
            review_status: None,
            context_usage: s.context_usage(),
            id: s.id.clone(),
            title: s.title.clone(),
            search_aliases: vec![s.title.clone()],
            mobile_title: None,
            mobile_alias: s.mobile_title.clone(),
            allowed_agents: s.allowed_agents.clone(),
            updated_at: s.updated_at.clone(),
            last_execution: s.last_execution.clone(),
            running_count,
            active_loop: None,
            route_key: None,
            queued_count,
            project_id: s.project_id.clone(),
            message_count: s.messages.len(),
            message_edits,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PauseTarget {
    pub batch: String,
    pub step: usize,
    pub revision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PausedTaskSummary {
    pub target: PauseTarget,
    pub task_id: String,
    pub status: TaskStatus,
    pub session_id: Option<String>,
    pub paused_state: PausedTaskState,
}

impl PausedTaskSummary {
    pub fn from_record(record: &TaskRecord, session: &Session) -> Option<Self> {
        Some(Self {
            target: crate::runner::mobile::pause_target(record, session)?,
            task_id: record.task_id.clone(),
            status: record.status,
            session_id: record.session_id.clone(),
            paused_state: record.paused_state.clone()?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSnapshot {
    pub tasks: Vec<PausedTaskSummary>,
    #[serde(default)]
    pub sessions: Vec<SessionSummary>,
    #[serde(default)]
    pub projects: Vec<Project>,
    #[serde(default)]
    pub live_runs: Vec<LiveStepRun>,
    pub poller_status: String,
    pub last_poll_at: Option<String>,
    pub config: AppConfig,
}
