export type ExecutionMode = "Serial" | "Parallel";
export type AgentKind = "Gemini" | "Gpt" | "DeepSeek";
export type DispatchTarget = "Auto" | AgentKind;
export type ChatSender = "Me" | "Muse" | "Gemini" | "Gpt" | "DeepSeek";
export type PermissionMode = "FullControl" | "AskApproval";
export type ProcessEventKind = "Thinking" | "Command" | "FileOp" | "ToolCall" | "Watchdog";
export type ProcessEventStatus = "Running" | "Done" | "Error" | "Denied";
export type TaskStatus =
  | "Pending"
  | "Running"
  | "Paused"
  | "Interrupted"
  | "RetryingSend"
  | "SendFailed"
  | "Completed";

export type EffortLevel = "Ultra" | "Max" | "XHigh" | "High" | "Medium" | "Low";

export interface TaskStep {
  index: number;
  agent: AgentKind;
  instruction: string;
  model?: string | null;
  effort: EffortLevel;
  effective_effort?: string | null;
  auto_routed?: boolean;
}

export interface DispatchTask {
  task_id: string;
  description: string;
  mode: ExecutionMode;
  steps: TaskStep[];
  requirements: string;
  expected_return: string;
  checkpoints: string;
  reply_to: string;
  email_id: string;
}

export interface CompletedStepOutput {
  step_index: number;
  agent: AgentKind;
  output: string;
  is_review_step?: boolean;
}

export interface QuotaWait {
  account: string;
  reset_at?: number | null;
  next_check_at: number;
  checks: number;
  checking: boolean;
}

export interface PausedTaskState {
  quota_wait?: QuotaWait | null;
  task: DispatchTask;
  session_id: string;
  session_title: string;
  project_note?: string | null;
  muse_msg_id?: string;
  failed_step_pos: number;
  failed_agent: AgentKind;
  failure_reason: string;
  completed_outputs: CompletedStepOutput[];
  notes: string[];
  review_step_indices: number[];
  partial_progress_summary?: string[];
}

export interface ProcessEvent {
  id: string;
  kind: ProcessEventKind;
  title: string;
  detail?: string | null;
  status: ProcessEventStatus;
  duration_ms?: number | null;
  timestamp: string;
}

export interface PendingApproval {
  request_id: string;
  run_id: string;
  session_id: string;
  agent: AgentKind;
  tool_name: string;
  summary: string;
  detail: string;
}

export interface LiveStepRun {
  run_id: string;
  session_id: string;
  task_id: string;
  step_index: number;
  agent: AgentKind;
  model?: string | null;
  effort?: string | null;
  label: string;
  elapsed_secs: number;
  events: ProcessEvent[];
  pending_approval?: PendingApproval | null;
}

export interface Project {
  id: string;
  name: string;
  path: string;
  created_at: string;
}

export interface Attachment {
  id: string;
  file_name: string;
  file_path: string;
  mime_type: string;
  size_bytes: number;
  is_image: boolean;
  source_paths?: string[];
}

export interface AttachmentUpload {
  file_name: string;
  mime_type: string;
  data_base64: string;
}

export interface TaskRecord {
  task_id: string;
  description: string;
  mode: ExecutionMode;
  status: TaskStatus;
  current_step: string;
  logs: string[];
  created_at: string;
  updated_at: string;
  session_id?: string | null;
  paused_state?: PausedTaskState | null;
}

export interface ChatMessage {
  id: string;
  sender: ChatSender;
  content: string;
  timestamp: string;
  task_id?: string | null;
  attachments?: Attachment[];
  is_status?: boolean;
  process_events?: ProcessEvent[];
  process_duration_secs?: number | null;
  is_queued?: boolean;
}

export interface AgentNativeSession {
  session_id: string;
  last_synced_message_id?: string | null;
}

export interface Session {
  id: string;
  title: string;
  allowed_agents: AgentKind[];
  created_at: string;
  updated_at: string;
  messages: ChatMessage[];
  native_sessions?: Record<string, AgentNativeSession>;
  last_execution?: string | null;
  running_count: number;
  queued_count?: number;
  project_id?: string | null;
}

export interface AppConfig {
  gmail_account: string;
  gmail_app_password: string;
  deepseek_api_key: string;
  poll_interval_secs: number;
  permission_mode: PermissionMode;
  context_max_messages: number;
  context_max_kb: number;
  context_quota_percent: number;
}

export interface AgentCapability {
  agent: AgentKind;
  name: string;
  models: string[];
  efforts: string[];
  model_efforts: Record<string, string[]>;
  model_default_efforts?: Record<string, string>;
  queried_live: boolean;
  note: string | null;
}

export interface AgentModelSelection {
  model: string;
  effort: string;
  available_efforts: string[];
}

export interface SemanticRouterConfig {
  enabled: boolean;
  agent: string;
  model: string;
}

export interface ModelSettingsPayload {
  capabilities: AgentCapability[];
  selections: Record<string, AgentModelSelection>;
  semantic_router: SemanticRouterConfig;
  watchdog_enabled: boolean;
  llm_parser_fallback_enabled: boolean;
  roles_file_path: string;
}

export interface SaveModelResult {
  payload: ModelSettingsPayload;
  warnings: string[];
}

export interface SendMessageResult {
  session_id: string;
  snapshot: AppSnapshot;
}

export interface AppSnapshot {
  tasks: TaskRecord[];
  sessions: Session[];
  projects: Project[];
  live_runs: LiveStepRun[];
  poller_status: string;
  last_poll_at: string | null;
  config: AppConfig;
}
