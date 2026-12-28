import { applyProgress, type LiveProgress } from "./progress";
import {
  buildEditableSelections,
  changedModelSelections,
  pickTakeoverDefaultEffort,
  settingsEfforts,
  takeoverLiveEfforts,
  takeoverLiveModels,
  takeoverOtherAgentsNotice,
  takeoverQueryNotice,
  type TakeoverQueryStatus,
} from "./modelSettings";
import { quotaWaitDetail, quotaWaitLabel, remainingPausedSteps } from "./quotaWait";
import React, { useEffect, useMemo, useRef, useState } from "react";
import { invoke as native } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Update } from "@tauri-apps/plugin-updater";
import { MarkdownView, normalizeLocalPathKey } from "./MarkdownView";
import { CodexAccountsSettings } from "./CodexAccountsSettings";
import { MobileAccessSettings } from "./MobileAccessSettings";
import { useTaskAlerts } from "./useTaskAlerts";
import { revealAlert, titles as alertTitles, type TaskAlert } from "./taskAlerts";
import { Icon, PhoneBar, PhoneLinks, PhoneNav, useDrawerSwipe, usePhoneBack, type Phone } from "./mobile/ChatChrome";
import { ChatOptions, phoneAgents, type ChatMode, type Overrides } from "./mobile/ChatOptions";
import { editSentMask, WorkspacePaused } from "./mobile/protocol";
import type {
  AgentCapability,
  AgentKind,
  AgentModelSelection,
  AppConfig,
  AppSnapshot,
  Attachment,
  AttachmentUpload,
  ChatMessage,
  ChatSender,
  DispatchTarget,
  LiveStepRun,
  ModelSettingsPayload,
  PausedTaskState,
  PermissionMode,
  ProcessEvent,
  ProcessEventKind,
  ProcessEventStatus,
  Project,
  SaveModelResult,
  SemanticRouterConfig,
  SendMessageResult,
  Session,
  TaskRecord,
} from "./types";

interface MemberMeta {
  name: string;
  badge: string;
  color: string;
  tint: string;
}

const MEMBER_META: Record<ChatSender, MemberMeta> = {
  Muse: { name: "Muse", badge: "M", color: "#7c3aed", tint: "#f3e8ff" },
  Gemini: { name: "Gemini", badge: "Ge", color: "#2563eb", tint: "#eff6ff" },
  Gpt: { name: "GPT", badge: "GP", color: "#059669", tint: "#ecfdf5" },
  DeepSeek: { name: "DeepSeek", badge: "DS", color: "#d97706", tint: "#fffbeb" },
  Me: { name: "我", badge: "我", color: "#111827", tint: "#f3f4f6" },
};

const NO_MESSAGES: ChatMessage[] = [];
const ALL_AGENTS: AgentKind[] = ["Gemini", "Gpt"];
const CUSTOM_MODEL_SENTINEL = "__CUSTOM_MODEL__";

function sessionAgents(session: Session) {
  // An explicit list containing only future agents must not expand to everyone.
  return session.allowed_agents?.length
    ? session.allowed_agents.filter(agent => ALL_AGENTS.includes(agent))
    : ALL_AGENTS;
}

interface PendingAttachment {
  tempId: string;
  file_name: string;
  mime_type: string;
  size_bytes: number;
  is_image: boolean;
  data_base64: string;
  preview_url?: string;
}

function agentDisplayName(agent: AgentKind): string {
  return agent === "Gpt" ? "GPT" : agent;
}

function agentShortBadge(agent: AgentKind): string {
  if (agent === "Gemini") return "Ge";
  if (agent === "Gpt") return "GP";
  return "DS";
}

function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function formatDurationMs(ms?: number | null): string {
  if (ms === undefined || ms === null) return "";
  if (ms < 1000) return `${ms}ms`;
  return `${(ms / 1000).toFixed(1)}s`;
}

function processKindIcon(kind: ProcessEventKind): string {
  switch (kind) {
    case "Thinking":
      return "💭";
    case "Command":
      return "⌘";
    case "FileOp":
      return "📄";
    case "ToolCall":
      return "⚙";
    case "Watchdog":
      return "👁";
  }
}

function processKindLabel(kind: ProcessEventKind): string {
  switch (kind) {
    case "Thinking":
      return "思考";
    case "Command":
      return "命令";
    case "FileOp":
      return "文件";
    case "ToolCall":
      return "工具";
    case "Watchdog":
      return "Watchdog";
  }
}

function processStatusLabel(status: ProcessEventStatus): string {
  switch (status) {
    case "Running":
      return "进行中";
    case "Done":
      return "完成";
    case "Error":
      return "失败";
    case "Denied":
      return "已拒绝";
  }
}

function knownProcessEvent(event: ProcessEvent) {
  return event && processKindLabel(event.kind) && processStatusLabel(event.status);
}

function formatShortTime(ts: string): string {
  if (!ts) return "";
  const now = new Date();
  const todayPrefix = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(
    2,
    "0"
  )}-${String(now.getDate()).padStart(2, "0")}`;
  if (ts.startsWith(todayPrefix)) {
    return ts.slice(11, 16);
  }
  return ts.slice(5, 10);
}

function isImageFileName(name: string, mime: string): boolean {
  if (mime.toLowerCase().startsWith("image/")) return true;
  const ext = name.split(".").pop()?.toLowerCase() ?? "";
  return ["png", "jpg", "jpeg", "gif", "webp", "bmp", "svg"].includes(ext);
}

function folderBaseName(pathStr: string): string {
  const cleaned = pathStr.replace(/[\\/]+$/, "");
  const parts = cleaned.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] || cleaned || "新项目";
}

function extractMarkdownImageTarget(line: string): string | null {
  const trimmed = line.trim();
  const match = trimmed.match(/^!\[[^\]]*\]\((.+)\)$/);
  if (!match) return null;
  let target = match[1].trim();
  if (target.startsWith("<") && target.endsWith(">")) {
    target = target.slice(1, -1).trim();
  } else {
    const titleIdx = target.search(/\s+["']/);
    if (titleIdx > 0) {
      target = target.slice(0, titleIdx).trim();
    }
  }
  return target || null;
}

function collectHiddenImageKeys(attachments: Attachment[]): Set<string> {
  const renderedKeys = new Set<string>();
  for (const att of attachments) {
    if (!att.is_image) continue;
    const fpKey = normalizeLocalPathKey(att.file_path);
    if (fpKey) renderedKeys.add(fpKey);
    for (const sp of att.source_paths ?? []) {
      const k = normalizeLocalPathKey(sp);
      if (k) renderedKeys.add(k);
    }
  }
  return renderedKeys;
}

function formatDisplayMessageContent(
  content: string,
  renderedKeys: Set<string>
): string {
  if (!content) return "";
  if (renderedKeys.size === 0) return content;

  const lines = content.split(/\r?\n/);
  const kept: string[] = [];
  let hiddenAny = false;

  for (const line of lines) {
    const target = extractMarkdownImageTarget(line);
    if (target) {
      const key = normalizeLocalPathKey(target);
      if (key && renderedKeys.has(key)) {
        hiddenAny = true;
        continue;
      }
    }
    kept.push(line);
  }

  if (!hiddenAny) return content;

  const collapsed: string[] = [];
  for (const line of kept) {
    const isBlank = line.trim() === "";
    if (isBlank && (collapsed.length === 0 || collapsed[collapsed.length - 1].trim() === "")) {
      continue;
    }
    collapsed.push(line);
  }
  while (collapsed.length > 0 && collapsed[collapsed.length - 1].trim() === "") {
    collapsed.pop();
  }
  return collapsed.join("\n");
}

function readFileAsBase64(file: File): Promise<{ base64: string; dataUrl: string }> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const result = String(reader.result ?? "");
      const idx = result.indexOf(",");
      const base64 = idx >= 0 ? result.slice(idx + 1) : result;
      resolve({ base64, dataUrl: result });
    };
    reader.onerror = () => reject(new Error(`读取文件 ${file.name} 失败`));
    reader.readAsDataURL(file);
  });
}

function formatEffortLabel(agentName: string, effort: string): string {
  if (agentName === "DeepSeek" && effort === "none") {
    return "none（关闭思考）";
  }
  return effort;
}

function ProjectSessions({ sessions, renderItem }: {
  sessions: Session[];
  renderItem: (session: Session, nested: boolean) => React.ReactNode;
}) {
  const [visibleCount, setVisibleCount] = useState(5);
  const hasMore = visibleCount < sessions.length;

  return (
    <div className="ag-project-sessions">
      {sessions.length === 0 ? (
        <div className="ag-project-sessions-empty">暂无会话</div>
      ) : sessions.slice(0, visibleCount).map((session) => renderItem(session, true))}
      {hasMore && (
        <button type="button" className="ag-section-add-btn"
          onClick={() => setVisibleCount((count) => Math.min(count + 5, sessions.length))}>
          展开更多
        </button>
      )}
    </div>
  );
}

export default function App({phone}:{phone?:Phone}) {
  const invoke=phone?.invoke??native;
  const [sidebar,setSidebar]=useState(false);
  const [search, setSearch] = useState("");
  const [readingHistory, setReadingHistory] = useState(false);
  const [options,setOptions]=useState(false);
  const [syncError,setSyncError]=useState("");
  const edited = useRef(new Set<keyof AppConfig>());
  const [mobileAlerts,setMobileAlerts] = useState<TaskAlert[]>([]);
  const [snapshot, setSnapshot] = useState<AppSnapshot | null>(null);
  const [liveRuns, setLiveRuns] = useState<LiveStepRun[]>([]);
  const [showSettings, setShowSettings] = useState(false);
  const [availableUpdate, setAvailableUpdate] = useState<Update | null>(null);
  const [updateMessage, setUpdateMessage] = useState("");
  const [updateBusy, setUpdateBusy] = useState(false);
  const [showUpdateDialog, setShowUpdateDialog] = useState(false);
  const [updateProgress, setUpdateProgress] = useState<number | undefined>();
  const updateBusyRef = useRef(false);
  const initialUpdateCheckRef = useRef(false);

  useEffect(() => {
    if (phone) return;
    const online = () => void native("network_restored").catch(console.warn);
    window.addEventListener("online", online);
    return () => window.removeEventListener("online", online);
  }, [!!phone]);

  const checkForUpdates = async (manual = true) => {
    if(phone) {
      if(!manual || updateBusyRef.current) return;
      updateBusyRef.current=true;
      setUpdateBusy(true);
      setUpdateMessage("正在检查更新…");
      try { setUpdateMessage(await native<string>("check_mobile_update")); }
      catch(e) { setUpdateMessage(String(e)); }
      finally { updateBusyRef.current=false; setUpdateBusy(false); }
      return;
    }
    if (updateBusyRef.current) return;
    updateBusyRef.current = true;
    setUpdateBusy(true);
    setUpdateMessage("正在检查更新…");
    try {
      const metadata = await native<ConstructorParameters<typeof Update>[0] | null>("check_desktop_update");
      const update = metadata && new Update(metadata);
      setAvailableUpdate(update);
      setUpdateMessage(update ? `发现新版本 ${update.version}` : "已是最新版本");
      setShowUpdateDialog(manual || update !== null);
    } catch (error) {
      console.warn("检查更新失败", error);
      setAvailableUpdate(null);
      setUpdateMessage(manual ? "检查更新失败，请检查网络连接后重试" : "");
      setShowUpdateDialog(manual);
    } finally {
      updateBusyRef.current = false;
      setUpdateBusy(false);
    }
  };

  const dismissUpdate = () => {
    if (updateBusyRef.current) return;
    void availableUpdate?.close().catch(() => {});
    setAvailableUpdate(null);
    setShowUpdateDialog(false);
  };

  const installUpdate = async () => {
    if (!availableUpdate || updateBusyRef.current) return;
    updateBusyRef.current = true;
    setUpdateBusy(true);
    setUpdateProgress(undefined);
    let downloaded = 0;
    let total = 0;
    try {
      setUpdateMessage("正在下载更新…");
      await availableUpdate.download((event) => {
        if (event.event === "Started") total = event.data.contentLength ?? 0;
        if (event.event === "Progress") {
          downloaded += event.data.chunkLength;
          setUpdateProgress(total ? Math.min(100, downloaded / total * 100) : undefined);
          setUpdateMessage(total
            ? `正在下载更新：${Math.min(100, Math.round(downloaded / total * 100))}%`
            : `正在下载更新：${(downloaded / 1024 / 1024).toFixed(1)} MB`);
        }
      });
      setUpdateProgress(100);
      setUpdateMessage("下载及签名校验完成，正在启动安装程序…");
      await availableUpdate.install();
    } catch (error) {
      console.warn("下载或安装更新失败", error);
      setUpdateMessage("更新失败，请稍后重试");
    } finally {
      updateBusyRef.current = false;
      setUpdateBusy(false);
    }
  };

  useEffect(() => {
    if (initialUpdateCheckRef.current) return;
    initialUpdateCheckRef.current = true;
    void checkForUpdates(false);
  }, []);


  // Session navigation & lazy new-session draft state
  const [activeSessionId, setActiveSessionId] = useState<string | null>(null);
  const [isDraftNew, setIsDraftNew] = useState(!!phone);
  const [draftTitle, setDraftTitle] = useState("");
  const [draftAllowed, setDraftAllowed] = useState<AgentKind[]>(phone ? phoneAgents : ALL_AGENTS);
  const [draftOrigin, setDraftOrigin] = useState<string | null>(null);
  const [confirmDeleteSession, setConfirmDeleteSession] = useState<Session | null>(null);

  // Projects sidebar state & modals
  const [collapsedProjects, setCollapsedProjects] = useState<Record<string, boolean>>({});
  const [visibleUncategorizedCount, setVisibleUncategorizedCount] = useState(10);
  const lastUncategorizedScrollTop = useRef(0);
  const [addProjectModal, setAddProjectModal] = useState<{
    path: string;
    name: string;
    customName?: boolean;
  } | null>(null);
  const [renameProjectModal, setRenameProjectModal] = useState<{
    project: Project;
    name: string;
  } | null>(null);
  const [confirmDeleteProject, setConfirmDeleteProject] = useState<Project | null>(null);
  const [moveSessionModal, setMoveSessionModal] = useState<Session | null>(null);
  const [projectError, setProjectError] = useState<string | null>(null);

  // Expandable thinking/process panels for completed messages & live event details
  const [expandedProcessMsgs, setExpandedProcessMsgs] = useState<Record<string, boolean>>({});
  const [expandedLiveDetails, setExpandedLiveDetails] = useState<Record<string, boolean>>({});
  const [submittingApprovalId, setSubmittingApprovalId] = useState<string | null>(null);

  // Basic settings + global permission mode
  const [gmailAccount, setGmailAccount] = useState("");
  const [doneRecipients, setDoneRecipients] = useState<string | null>(null);
  const [gmailPassword, setGmailPassword] = useState("");
  const [deepseekKey, setDeepseekKey] = useState("");
  const [pollInterval, setPollInterval] = useState(30);
  const [contextMaxMessages, setContextMaxMessages] = useState(100);
  const [contextMaxKb, setContextMaxKb] = useState(200);
  const [contextQuotaPercent, setContextQuotaPercent] = useState(50);
  const [permissionMode, setPermissionMode] = useState<PermissionMode>("FullControl");
  const [saveMessage, setSaveMessage] = useState<string | null>(null);
  const [permSaveMessage, setPermSaveMessage] = useState<string | null>(null);

  // Model-first settings (backed directly by agent-roles.json)
  const [capabilities, setCapabilities] = useState<AgentCapability[]>([]);
  const [loadedSelections, setLoadedSelections] = useState<Record<string, AgentModelSelection>>({});
  const [selectionsDraft, setSelectionsDraft] = useState<
    Record<string, AgentModelSelection>
  >({});
  const [customInputAgents, setCustomInputAgents] = useState<
    Record<string, boolean>
  >({});
  const [semanticRouterDraft, setSemanticRouterDraft] =
    useState<SemanticRouterConfig>({
      enabled: true,
      agent: "DeepSeek",
      model: "deepseek-flash",
    });
  const [watchdogEnabledDraft, setWatchdogEnabledDraft] = useState(true);
  const [llmParserFallbackDraft, setLlmParserFallbackDraft] = useState(true);
  const [customRouterModel, setCustomRouterModel] = useState(false);
  const [rolesFilePath, setRolesFilePath] = useState("");
  const [loadingCaps, setLoadingCaps] = useState(false);
  const [modelSaveMsg, setModelSaveMsg] = useState<string | null>(null);
  const [modelSaveError, setModelSaveError] = useState<string | null>(null);
  const [modelWarnings, setModelWarnings] = useState<string[]>([]);

  // Composer & attachments
  // A phone can switch chats while a file is being read or a send is in flight.
  const phoneComposer = useRef(0);
  // Keep drafts in this desktop binding only. Async file reads and send receipts
  // retain their original key even if a notification opens another conversation.
  type Draft = { text: string; sent?: boolean[]; files: PendingAttachment[]; projectId?: string | null };
  const [drafts, setDrafts] = useState(() => new Map<string, Draft>());
  // Changing the destination in the options sheet must not switch drafts.
  // Only opening a new chat from the drawer selects a different project draft.
  const draftKey = !phone ? "desktop" : isDraftNew ? "new:" + (draftOrigin ?? "") : "session:" + activeSessionId;
  // File reads started before the first receipt follow the new session, even
  // when the file finishes loading after the input has switched to it.
  const draftTarget = useMemo(() => ({key: draftKey}), [draftKey]);
  const draft = drafts.get(draftKey);
  const draftProjectId = draft?.projectId === undefined ? draftOrigin : draft.projectId;
  const {text: inputText, files: pendingFiles} = draft ?? {text:"", files:[]};
  function editDraft(edit: (draft: Draft) => Draft, destination?: string) {
    const source = draftTarget.key;
    const target = destination ?? source;
    draftTarget.key = target;
    setDrafts(prev => {
      const next = new Map(prev);
      const value = edit(prev.get(source) ?? {text:"", files:[]});
      next.delete(source);
      if (value.text || value.files.length || value.projectId !== undefined) next.set(target, value);
      return next;
    });
  }
  function setDraftProjectId(projectId: string | null) {
    if (!phone || !isDraftNew) setDraftOrigin(projectId);
    else editDraft(d => ({...d, projectId: projectId === draftOrigin ? undefined : projectId}));
  }
  function setInputText(text: React.SetStateAction<string>) {
    editDraft(d => {
      const next=typeof text === "function" ? text(d.text) : text;
      return {...d,text:next,sent:d.sent && editSentMask(d.text,next,d.sent)};
    });
  }
  function setPendingFiles(files: React.SetStateAction<PendingAttachment[]>) {
    editDraft(d => ({...d, files: typeof files === "function" ? files(d.files) : files}));
  }
  const [selectedAgent, setSelectedAgent] = useState<DispatchTarget | null>("Auto");
  const [chatMode, setChatMode] = useState<ChatMode | null>(null);
  const [overrides, setOverrides] = useState<Overrides>({});
  const [listening, setListening] = useState(false);
  const [isDragging, setIsDragging] = useState(false);
  const [sending, setSending] = useState(false);
  const [sendError, setSendError] = useState<string | null>(null);
  const [confirmInterruptModal, setConfirmInterruptModal] = useState(false);
  const [interrupting, setInterrupting] = useState(false);
  const [takeoverModal, setTakeoverModal] = useState<{
    task: TaskRecord;
    paused: PausedTaskState;
    agent: AgentKind;
    model: string;
    effort: string;
    extra: string;
  } | null>(null);
  const [submittingTakeover, setSubmittingTakeover] = useState(false);
  const [takeoverModelQuery, setTakeoverModelQuery] = useState<{
    status: TakeoverQueryStatus;
    error: string | null;
  }>({ status: "idle", error: null });
  const takeoverQuerySeqRef = useRef(0);

  const closeTakeoverModal = () => {
    takeoverQuerySeqRef.current++;
    setTakeoverModelQuery({ status: "idle", error: null });
    setTakeoverModal(null);
  };

  useEffect(() => {
    if (!takeoverModal) return;
    const cap = capabilities.find((c) => c.agent === takeoverModal.agent);
    const step = takeoverModal.paused.task.steps[takeoverModal.paused.failed_step_pos];
    const origModel = step?.agent === takeoverModal.agent ? step?.model?.trim() || "" : "";
    const effectiveModel =
      takeoverModal.model.trim() ||
      origModel ||
      loadedSelections[agentDisplayName(takeoverModal.agent)]?.model ||
      "";
    const available = takeoverLiveEfforts(cap, effectiveModel);
    if (available.length && takeoverModal.effort && !available.includes(takeoverModal.effort)) {
      setTakeoverModal((prev) =>
        prev ? { ...prev, effort: pickTakeoverDefaultEffort(cap, effectiveModel) } : null
      );
    }
  }, [capabilities, loadedSelections, takeoverModal]);

  // Image preview cache (file_path -> data URL) and lightbox state
  const [imageUrls, setImageUrls] = useState<Record<string, string>>({});
  const [lightboxAtt, setLightboxAtt] = useState<{
    fileName: string;
    filePath: string;
    url: string;
  } | null>(null);

  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const messagesEndRef = useRef<HTMLDivElement | null>(null);
  const dragDepthRef = useRef(0);
  const initializedSelectionRef = useRef(false);

  useEffect(() => {
    if (phone && !phone.ready) return;
    let disposed = false;
    const stops: (() => void)[] = [];
    const track = (stop: () => void) => {
      if (disposed) stop();
      else stops.push(stop);
    };
    // Register before reading the initial state. Replay events received during the IPC round trip.
    let pending: (() => void)[] | null = [];
    const deliver = (update: () => void) => {
      if (disposed) return;
      if (pending) pending.push(update);
      else update();
    };
    Promise.allSettled(phone ? [] : [
      listen<AppSnapshot>("harness:state-changed", ({ payload }) => deliver(() => {
        setSnapshot(payload);
        setPermissionMode(payload.config.permission_mode ?? "FullControl");
      })).then(track),
      listen<[string, string | null]>("harness:poller-status", ({ payload }) => deliver(() => {
        const [poller_status, last_poll_at] = payload;
        setSnapshot(prev => prev && { ...prev, poller_status, last_poll_at });
      })).then(track),
      listen<LiveStepRun[]>("harness:live-runs-changed", ({ payload }) => deliver(() => {
        setLiveRuns(payload);
      })).then(track),
      listen<LiveProgress>("harness:live-progress", ({ payload }) => deliver(() => {
        setLiveRuns(prev => applyProgress(prev, payload));
      })).then(track),
    ])
      .then(async results => {
        if (disposed) return;
        for (const result of results) {
          if (result.status === "rejected") console.error("事件监听失败", result.reason);
        }
        pending = [];
        const snap = await invoke<AppSnapshot>("get_snapshot");
        if (disposed) return;
        setSnapshot(snap);
        setLiveRuns(snap.live_runs);
        syncSettings(snap);
        if (!phone && !initializedSelectionRef.current) {
          initializedSelectionRef.current = true;
          if (snap.sessions.length > 0) {
            setActiveSessionId(snap.sessions[0].id);
            setIsDraftNew(false);
          } else {
            setActiveSessionId(null);
            setIsDraftNew(true);
          }
        }
      })
      .catch(err => {
        if (disposed) return;
        if (phone && (err instanceof WorkspacePaused || document.hidden)) return;
        if (phone) setSyncError(err instanceof Error ? err.message : String(err));
        else console.error("get_snapshot failed:", err);
      })
      .finally(() => {
        if (!disposed) pending?.forEach(update => update());
        pending = null;
      });

    return () => {
      disposed = true;
      stops.forEach(stop => stop());
    };
  }, [phone?.ready, invoke]);

  function syncSettings(snap: AppSnapshot & {alerts?:TaskAlert[]}) {
    // A future notification must not open a chat or clear an earlier unread item.
    if (phone && snap.alerts) setMobileAlerts(snap.alerts.filter(alert =>
      alert && Object.prototype.hasOwnProperty.call(alertTitles, alert.kind)
    ));
    if(!edited.current.has("gmail_account")) setGmailAccount(snap.config.gmail_account ?? "");
    if(!edited.current.has("done_recipients")) setDoneRecipients(snap.config.done_recipients?.join(", ") ?? null);
    if(!edited.current.has("gmail_app_password")) setGmailPassword(snap.config.gmail_app_password);
    if(!edited.current.has("deepseek_api_key")) setDeepseekKey(snap.config.deepseek_api_key);
    if(!edited.current.has("poll_interval_secs")) setPollInterval(snap.config.poll_interval_secs || 30);
    if(!edited.current.has("context_max_messages")) setContextMaxMessages(snap.config.context_max_messages || 100);
    if(!edited.current.has("context_max_kb")) setContextMaxKb(snap.config.context_max_kb || 200);
    if(!edited.current.has("context_quota_percent")) setContextQuotaPercent(snap.config.context_quota_percent || 50);
    if(!edited.current.has("permission_mode")) setPermissionMode(snap.config.permission_mode ?? "FullControl");
  }

  // A tool page may have already restored the link while chat was hidden.
  // Do not paint the old snapshot failure on the first frame back.
  React.useLayoutEffect(()=>{
    if (phone?.ready && !phone.paused) setSyncError("");
  },[phone?.ready,phone?.paused]);
  useEffect(()=>{
    if(!phone?.ready || phone.paused) return;
    let ended=false, timer=0, generation=0;
    if(showSettings && phone.accounts) void loadModelSettings(true);
    async function sync(){
      const ticket=++generation;
      if(!document.hidden) {
        try {
          const next=await invoke<AppSnapshot>("get_snapshot");
          if(!ended && ticket===generation){syncSettings(next);setSnapshot(next);setLiveRuns(next.live_runs);setSyncError("")}
        }catch(e){if(!ended && ticket===generation && !document.hidden && !(e instanceof WorkspacePaused))setSyncError(e instanceof Error ? e.message : String(e))}
      }
      if(!ended && ticket===generation)timer=window.setTimeout(sync,4000);
    }
    const resume=()=>{
      generation++;
      clearTimeout(timer);
      if(!document.hidden){setSyncError("");void sync()}
    };
    document.addEventListener("visibilitychange",resume);
    timer=window.setTimeout(sync,showSettings?0:4000);
    return ()=>{ended=true;clearTimeout(timer);document.removeEventListener("visibilitychange",resume)};
  },[showSettings,phone?.ready,phone?.paused,phone?.accounts]);

  const canInterrupt=!phone || phone.tasks && phone.canAct("interrupt");
  const canTakeover=!phone || phone.tasks && phone.canAct("takeover");
  const chatOptions=!!phone?.chatOptions && (!phone.legacy || !!snapshot?.chat_options);
  useEffect(()=>{
    if (phone?.tasks && chatOptions && !phone.paused && !capabilities.length) void loadModelSettings(false);
  },[phone?.tasks,phone?.paused,chatOptions]);
  useEffect(()=>{
    if (!phone) return;
    setOptions(false);
    if (!canInterrupt) setConfirmInterruptModal(false);
    if (!canTakeover) closeTakeoverModal();
    if (!phone.tasks) {
      setAddProjectModal(null);
      setRenameProjectModal(null);
      setConfirmDeleteProject(null);
      setConfirmDeleteSession(null);
      setMoveSessionModal(null);
    }
    if (!phone.ready || !phone.files) setLightboxAtt(null);
    if (!phone.accounts) setShowSettings(false);
  },[phone?.ready,phone?.tasks,phone?.accounts,phone?.files,phone?.canControl,canInterrupt,canTakeover]);

  const sessions = snapshot?.sessions ?? [];
  const projects = snapshot?.projects ?? [];

  const projectById = useMemo(() => {
    const map: Record<string, Project> = {};
    for (const p of projects) {
      map[p.id] = p;
    }
    return map;
  }, [projects]);

  const uncategorizedSessions = useMemo(
    () => sessions.filter((s) => !s.project_id || !projectById[s.project_id]),
    [sessions, projectById]
  );

  const query = phone?.ready && sidebar ? search.trim().toLowerCase() : "";
  const matches = query ? sessions.filter(s =>
    s.title.toLowerCase().includes(query) ||
    (s.project_id && projectById[s.project_id]?.name.toLowerCase().includes(query))
  ) : null;

  const sessionsByProject = useMemo(() => {
    const grouped: Record<string, Session[]> = {};
    for (const p of projects) {
      grouped[p.id] = [];
    }
    for (const s of sessions) {
      if (s.project_id && grouped[s.project_id]) {
        grouped[s.project_id].push(s);
      }
    }
    return grouped;
  }, [sessions, projects]);

  const activeSession = useMemo(() => {
    if (isDraftNew || !activeSessionId) return null;
    return sessions.find((s) => s.id === activeSessionId) ?? null;
  }, [sessions, activeSessionId, isDraftNew]);

  const activeSessionProject = useMemo(() => {
    if (!activeSession?.project_id) return null;
    return projectById[activeSession.project_id] ?? null;
  }, [activeSession, projectById]);

  // If the currently selected session was deleted externally, fall back cleanly
  useEffect(() => {
    if (phone && !isDraftNew && activeSessionId && !activeSession) {
      handleStartNewDraft(null, true);
    } else if (!isDraftNew && activeSessionId && sessions.length > 0 && !activeSession) {
      setActiveSessionId(sessions[0].id);
    } else if (!isDraftNew && activeSessionId && sessions.length === 0) {
      setActiveSessionId(null);
      setIsDraftNew(true);
    }
  }, [isDraftNew, activeSessionId, sessions, activeSession]);

  const effectiveAllowedAgents: AgentKind[] = useMemo(() => {
    if (isDraftNew) {
      return draftAllowed.length > 0 ? draftAllowed : ALL_AGENTS;
    }
    return activeSession ? sessionAgents(activeSession) : ALL_AGENTS;
  }, [isDraftNew, draftAllowed, activeSession]);
  const multiMode = chatOptions && phoneAgents.every(a=>effectiveAllowedAgents.includes(a))
    ? (chatMode==="ReverseSerial" && !phone?.reverseSerial ? null : chatMode) : null;
  const dispatchLabel = multiMode ? (multiMode==="Serial" ? "GPT → Gemini" : multiMode==="ReverseSerial" ? "Gemini → GPT" : "并发") :
    selectedAgent==="Auto" ? "自动派发" : selectedAgent ? (chatOptions && overrides[selectedAgent]?.model) || agentDisplayName(selectedAgent) : "仅记录";
  const composerProject=(isDraftNew ? projectById[draftProjectId||""] : activeSessionProject)?.name;

  // Ensure selected dispatch target is always permitted in the active session
  useEffect(() => {
    if (!effectiveAllowedAgents.length) {
      setSelectedAgent(null);
    } else if (
      selectedAgent &&
      selectedAgent !== "Auto" &&
      !effectiveAllowedAgents.includes(selectedAgent)
    ) {
      setSelectedAgent("Auto");
    }
  }, [selectedAgent, effectiveAllowedAgents]);

  const [history, setHistory] = useState<{
    id: string;
    messages: ChatMessage[];
    error?: string;
  } | null>(null);
  const historyId = phone && !phone.ready ? undefined : activeSession?.id;
  const messages = history && history.id === historyId ? history.messages : NO_MESSAGES;

  useEffect(() => {
    if (!historyId || (phone && showSettings)) {
      setHistory(null);
      return;
    }
    let generation = 0;
    const readHistory = () => {
      const ticket=++generation;
      if (phone && document.hidden) return;
      invoke<ChatMessage[]>("get_session_messages", { sessionId: historyId })
        .then(items => {
          if (ticket!==generation) return;
          // Ignore unknown chat records before rendering or fetching their attachments.
          const messages = phone ? items.filter(msg =>
            msg && Object.prototype.hasOwnProperty.call(MEMBER_META, msg.sender) && typeof msg.content === "string"
          ) : items;
          setHistory({ id: historyId, messages });
        })
        .catch(err => {
          if (ticket!==generation || err instanceof WorkspacePaused) return;
          setHistory(prev => ({
            id: historyId,
            messages: prev?.id === historyId ? prev.messages : NO_MESSAGES,
            error: "读取会话失败：" + String(err),
          }));
        });
    };
    readHistory();
    if (phone) document.addEventListener("visibilitychange", readHistory);
    return () => { generation++; document.removeEventListener("visibilitychange",readHistory); };
  }, [historyId, activeSession?.message_count, activeSession?.message_edits, phone && showSettings]);

  const activeLiveRuns = useMemo(() => {
    if (isDraftNew || !activeSessionId) return [];
    return liveRuns.filter((r) => r.session_id === activeSessionId);
  }, [liveRuns, activeSessionId, isDraftNew]);

  const activePausedTasks = useMemo(() => {
    if (isDraftNew || !activeSessionId || !snapshot) return [];
    return snapshot.tasks.filter(
      (t) =>
        t.status === "Paused" &&
        t.session_id === activeSessionId &&
        Boolean(t.paused_state)
    );
  }, [snapshot, activeSessionId, isDraftNew]);

  const pausedSessionIds = useMemo(() => {
    const ids = new Map<string, string>();
    for (const t of snapshot?.tasks ?? []) {
      if (t.status === "Paused" && t.session_id && t.paused_state) {
        if (t.paused_state.quota_wait || !ids.has(t.session_id)) {
          ids.set(t.session_id, quotaWaitLabel(t.paused_state.quota_wait));
        }
      }
    }
    return ids;
  }, [snapshot]);

  const liveEventCount = useMemo(
    () =>
      activeLiveRuns.reduce(
        (acc, r) => acc + (r.events?.length ?? 0) + (r.pending_approval ? 1 : 0),
        0
      ),
    [activeLiveRuns]
  );

  useEffect(() => {
    setReadingHistory(false);
  }, [activeSessionId, showSettings, isDraftNew]);

  useEffect(() => {
    if (readingHistory) return;
    messagesEndRef.current?.scrollIntoView({ behavior: phone ? "instant" : "smooth", block: "end" });
  }, [
    readingHistory,
    activeSessionId,
    messages.length,
    activeLiveRuns.length,
    activePausedTasks.length,
    liveEventCount,
  ]);

  const loadingImages = useRef(new Set<string>());
  const canOpenFiles=!phone || phone.ready && phone.files;
  useEffect(() => {
    if(!canOpenFiles)return;
    const pending = loadingImages.current;
    for (const msg of messages) {
      for (const att of msg.attachments ?? []) {
        const path = att.file_path;
        if (!att.is_image || imageUrls[path] || pending.has(path)) continue;
        pending.add(path);
        invoke<string>("read_attachment_data_url", { filePath: path })
          .then(url => setImageUrls(prev => ({ ...prev, [path]: url })))
          .catch(() => { /* Missing attachments retain their placeholder. */ })
          .finally(() => pending.delete(path));
      }
    }
  }, [messages, imageUrls, canOpenFiles]);

  const modalOpen=!!(lightboxAtt || confirmInterruptModal || takeoverModal || confirmDeleteSession ||
    confirmDeleteProject || addProjectModal || renameProjectModal || moveSessionModal);
  function closeLayer() {
    const dialog=document.querySelector<HTMLDialogElement>(".phone-workspace dialog[open]");
    if (dialog) dialog.close();
    else if (lightboxAtt) setLightboxAtt(null);
    else if (confirmInterruptModal) { if(!interrupting) setConfirmInterruptModal(false); }
    else if (takeoverModal) { if(!submittingTakeover) closeTakeoverModal(); }
    else if (confirmDeleteSession) setConfirmDeleteSession(null);
    else if (confirmDeleteProject) setConfirmDeleteProject(null);
    else if (addProjectModal) setAddProjectModal(null);
    else if (renameProjectModal) setRenameProjectModal(null);
    else if (moveSessionModal) setMoveSessionModal(null);
    else if (sidebar && search) setSearch("");
    else if (sidebar) setSidebar(false);
    else if (options) setOptions(false);
    else if (phone && showSettings) setShowSettings(false);
    else return false;
    return true;
  }
  usePhoneBack(closeLayer, !!phone && !phone.paused && (modalOpen || sidebar || options || showSettings));
  function openDrawer() {
    setSearch("");
    setOptions(false);
    setSidebar(true);
  }
  const swipe=useDrawerSwipe(!!phone && !phone.paused && !modalOpen && !options && (!showSettings || sidebar),
    sidebar, ()=>sidebar ? setSidebar(false) : openDrawer());

  useEffect(() => {
    if (phone || !modalOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") closeLayer();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [
    lightboxAtt,
    confirmInterruptModal,
    takeoverModal,
    confirmDeleteSession,
    confirmDeleteProject,
    addProjectModal,
    renameProjectModal,
    moveSessionModal,
    interrupting,
    submittingTakeover,
  ]);

  const [modelRevision, setModelRevision] = useState("");
  const applyLoadedPayload = (payload: ModelSettingsPayload) => {
    setModelRevision(payload.revision);
    setCapabilities(payload.capabilities);
    const built = buildEditableSelections(
      payload.capabilities,
      payload.selections
    );
    setLoadedSelections(built);
    setSelectionsDraft(built);
    const customFlags: Record<string, boolean> = {};
    for (const cap of payload.capabilities) {
      const m = built[cap.name]?.model ?? "";
      customFlags[cap.name] = Boolean(m && !cap.models.includes(m));
    }
    setCustomInputAgents(customFlags);
    const sr = payload.semantic_router ?? {
      enabled: true,
      agent: "DeepSeek",
      model: "deepseek-flash",
    };
    setSemanticRouterDraft(sr);
    setWatchdogEnabledDraft(payload.watchdog_enabled ?? true);
    setLlmParserFallbackDraft(payload.llm_parser_fallback_enabled ?? true);
    const srCap = payload.capabilities.find((c) => c.name === sr.agent);
    setCustomRouterModel(
      Boolean(sr.model && srCap && !srCap.models.includes(sr.model))
    );
    setRolesFilePath(payload.roles_file_path);
  };

  const loadModelSettings = async (refresh: boolean) => {
    setLoadingCaps(true);
    setModelSaveError(null);
    try {
      const payload = await invoke<ModelSettingsPayload>("get_model_settings", {
        refresh,
      });
      applyLoadedPayload(payload);
    } catch (err) {
      setModelSaveError(`加载模型配置失败: ${String(err)}`);
    } finally {
      setLoadingCaps(false);
    }
  };

  const handleToggleSettings = () => {
    if(phone && !phone.accounts) return;
    setSidebar(false);
    setOptions(false);
    setShowSettings((prev) => {
      const next = !prev;
      if (next) {
        setModelSaveMsg(null);
        setModelSaveError(null);
        setModelWarnings([]);
        setPermSaveMessage(null);
        if(!phone) void loadModelSettings(false).then(() => loadModelSettings(true));
      }
      return next;
    });
  };

  function canLeaveChat() {
    if (!phone) return true;
    if (listening || takeoverModal?.extra)
      return window.confirm("切换对话会放弃语音输入或未提交的接手说明，确定继续？");
    return !(inputText || pendingFiles.length) ||
      window.confirm("当前有未提交的草稿或附件，将保留在原对话中。确定切换？");
  }

  const handleStartNewDraft = (projectId: string | null = null, sessionDeleted = false) => {
    if (!sessionDeleted && (!isDraftNew || projectId!==draftOrigin) && !canLeaveChat()) return;
    if (phone?.target) phone.consumed();
    setSidebar(false);
    setOptions(false);
    if (phone) {
      phoneComposer.current++;
      setSelectedAgent("Auto");
      setChatMode(null);
      setOverrides({});
      setConfirmInterruptModal(false);
      closeTakeoverModal();
    }
    setShowSettings(false);
    setIsDraftNew(true);
    setActiveSessionId(null);
    setDraftTitle("");
    setDraftAllowed(phone ? phoneAgents : ALL_AGENTS);
    setDraftOrigin(projectId);
    setSendError(null);
    if (!phone) {
      setPendingFiles([]);
      setInputText("");
    }
  };

  const [jump, setJump] = useState<TaskAlert | null>(null);
  const desktopAlerts = useTaskAlerts(phone ? undefined : snapshot?.sessions, liveRuns.map(r => r.pending_approval?.request_id).join(","), target => {
    setShowSettings(false);
    setIsDraftNew(false);
    setActiveSessionId(target.session);
    setJump(target);
  }, !!phone);
  const alerts = phone ? {
    ...desktopAlerts,
    unread:mobileAlerts.filter(a=>phone.unread.includes(a.id)),
    readAlert:(a:TaskAlert)=>phone.read(a.id),
    readSession:(id:string)=>mobileAlerts.filter(a=>a.session===id&&phone.unread.includes(a.id)).forEach(a=>phone.read(a.id))
  } : desktopAlerts;
  useEffect(()=>{
    if(!phone?.target || !mobileAlerts.length) return;
    const item=mobileAlerts.find(a=>a.id===phone.target);
    if(!item) return;
    handleSelectSession(item.session, item);
  },[phone?.target,mobileAlerts]);
  useEffect(() => {
    // A history response may arrive while a tool covers the mounted chat.
    if (phone?.paused || !jump || jump.session !== historyId || history?.id !== historyId || history.error) return;
    const nodes = document.querySelectorAll<HTMLElement>("[data-alert-message],[data-alert-request],[data-alert-paused]");
    if (revealAlert(jump, Array.from(nodes))) {
      alerts.readAlert(jump);
      setJump(null);
    }
  }, [jump, history, historyId, activeLiveRuns, activePausedTasks, phone?.paused]);

  function handleSelectSession(sessionId: string, notification?: TaskAlert) {
    if (phone?.target) phone.consumed();
    if (activeSessionId !== sessionId && !canLeaveChat()) return;
    setSidebar(false);
    setOptions(false);
    if (phone && activeSessionId !== sessionId) {
      phoneComposer.current++;
      setSelectedAgent("Auto");
      setChatMode(null);
      setOverrides({});
      setConfirmInterruptModal(false);
      closeTakeoverModal();
    }
    if (!notification) alerts.readSession(sessionId);
    setJump(notification ?? null);
    setShowSettings(false);
    setIsDraftNew(false);
    setActiveSessionId(sessionId);
    setSendError(null);
  }

  const handleToggleDraftAgent = (agent: AgentKind) => {
    if (phone) setChatMode(null);
    setDraftAllowed((prev) => {
      if (prev.includes(agent)) {
        if (prev.length <= 1) return prev;
        return prev.filter((a) => a !== agent);
      }
      return (phone ? phoneAgents : ALL_AGENTS).filter((a) => prev.includes(a) || a === agent);
    });
  };

  const [folders,setFolders] = useState<{folders:string[];parent?:string;selectable:boolean}>();
  const [browsing,setBrowsing] = useState(false);
  const folderRequest = useRef(0);
  async function browseFolder(path:string) {
    const ticket=++folderRequest.current;
    setBrowsing(true);
    setProjectError(null);
    try {
      const data=await invoke<NonNullable<typeof folders>>("browse_projects",{path});
      if(ticket!==folderRequest.current)return;
      setFolders(data);
      setAddProjectModal(prev=>prev && {...prev,path,name:prev.customName ? prev.name : path ? folderBaseName(path) : ""});
    } catch(err) {
      if(ticket===folderRequest.current)setProjectError(String(err));
    } finally {
      if(ticket===folderRequest.current)setBrowsing(false);
    }
  }

  // --- Project Actions ---
  const handlePickProjectFolder = async () => {
    setProjectError(null);
    try {
      if(phone){
        folderRequest.current++;
        setFolders(undefined);
        setAddProjectModal({path:"",name:""});
        if(phone.projectBrowser)void browseFolder("");
        return;
      }
      const picked = await invoke<string | null>("pick_folder");
      if (!picked) return;
      setAddProjectModal({
        path: picked,
        name: folderBaseName(picked),
      });
    } catch (err) {
      setProjectError(`打开文件夹选择框失败: ${String(err)}`);
    }
  };

  const handleConfirmAddProject = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!addProjectModal || (phone && !phone.tasks)) return;
    if(phone && (browsing || !addProjectModal.path.trim() || folders?.selectable===false)){
      setProjectError("请先选择可用的电脑文件夹");return;
    }
    setProjectError(null);
    try {
      const updated = await invoke<AppSnapshot>("add_project", {
        path: addProjectModal.path,
        name: addProjectModal.name.trim() || null,
      });
      setSnapshot(updated);
      setAddProjectModal(null);
    } catch (err) {
      setProjectError(String(err));
    }
  };

  const handleConfirmRenameProject = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!renameProjectModal || (phone && !phone.tasks)) return;
    const trimmed = renameProjectModal.name.trim();
    if (!trimmed) return;
    try {
      const updated = await invoke<AppSnapshot>("rename_project", {
        projectId: renameProjectModal.project.id,
        name: trimmed,
      });
      setSnapshot(updated);
      setRenameProjectModal(null);
    } catch (err) {
      setProjectError(String(err));
    }
  };

  const handleConfirmDeleteProject = async () => {
    if (!confirmDeleteProject || (phone && !phone.tasks)) return;
    const pid = confirmDeleteProject.id;
    try {
      const updated = await invoke<AppSnapshot>("delete_project", {
        projectId: pid,
      });
      setSnapshot(updated);
      if (draftProjectId === pid) {
        setDraftProjectId(null);
      }
    } catch (err) {
      setProjectError(`移除项目失败: ${String(err)}`);
    } finally {
      setConfirmDeleteProject(null);
    }
  };

  const handleSetSessionProject = async (
    sessionId: string,
    projectId: string | null
  ) => {
    if (phone && !phone.tasks) return;
    try {
      const updated = await invoke<AppSnapshot>("set_session_project", {
        sessionId,
        projectId,
      });
      setSnapshot(updated);
      if (projectId) {
        setCollapsedProjects((prev) => ({ ...prev, [projectId]: false }));
      }
      setMoveSessionModal(null);
    } catch (err) {
      setSendError(`修改会话归属失败: ${String(err)}`);
    }
  };

  const handleConfirmDelete = async () => {
    if (!confirmDeleteSession || (phone && !phone.tasks)) return;
    const targetId = confirmDeleteSession.id;
    try {
      const updated = await invoke<AppSnapshot>("delete_session", {
        sessionId: targetId,
      });
      setSnapshot(updated);
      if (!phone && activeSessionId === targetId) {
        if (updated.sessions.length > 0) {
          setActiveSessionId(updated.sessions[0].id);
          setIsDraftNew(false);
        } else {
          setActiveSessionId(null);
          setIsDraftNew(true);
        }
      }
    } catch (err) {
      setSendError(`删除会话失败: ${String(err)}`);
    } finally {
      setConfirmDeleteSession(null);
    }
  };

  const handleRespondApproval = async (requestId: string, approved: boolean) => {
    if (submittingApprovalId === requestId) return;
    setSubmittingApprovalId(requestId);
    try {
      await invoke("respond_approval", { requestId, approved });
    } catch (err) {
      setSendError(`提交审批决定失败: ${String(err)}`);
    } finally {
      setSubmittingApprovalId(null);
    }
  };

  const persistConfig = async (nextPermMode: PermissionMode, target: "basic" | "perm") => {
    if (target === "basic") setSaveMessage(null);
    else setPermSaveMessage(null);

    const intervalNum =
      Number.isFinite(pollInterval) && pollInterval >= 5
        ? Math.floor(pollInterval)
        : 30;
    const ctxMaxMsgsNum =
      Number.isFinite(contextMaxMessages) && contextMaxMessages >= 10
        ? Math.min(1000, Math.floor(contextMaxMessages))
        : 100;
    const ctxMaxKbNum =
      Number.isFinite(contextMaxKb) && contextMaxKb >= 16
        ? Math.min(300, Math.floor(contextMaxKb))
        : 200;
    const ctxQuotaPctNum =
      Number.isFinite(contextQuotaPercent) && contextQuotaPercent >= 5
        ? Math.min(90, Math.floor(contextQuotaPercent))
        : 50;
    const payload: AppConfig = {
      gmail_account: gmailAccount.trim(),
      done_recipients: doneRecipients?.split(/[,，]/).map(s => s.trim()).filter(Boolean) ?? null,
      gmail_app_password: gmailPassword.trim(),
      deepseek_api_key: deepseekKey.trim(),
      poll_interval_secs: intervalNum,
      permission_mode: nextPermMode,
      context_max_messages: ctxMaxMsgsNum,
      context_max_kb: ctxMaxKbNum,
      context_quota_percent: ctxQuotaPctNum,
    };

    try {
      const updated = await invoke<AppSnapshot>("save_settings", {
        config: payload,
        ...(phone ? {fields:target==="perm"?["permission_mode"]:[...edited.current]} : {}),
      });
      setSnapshot(updated);
      if(phone && target==="basic") edited.current.clear();
      syncSettings(updated);
      if (target === "basic") {
        setSaveMessage("已保存");
        void loadModelSettings(true);
      } else {
        setPermSaveMessage(
          nextPermMode === "FullControl"
            ? "已切换为「完全控制」并立即生效"
            : "已切换为「请求申请」并立即生效"
        );
      }
    } catch (err) {
      if (target === "basic") setSaveMessage(`保存失败: ${String(err)}`);
      else setPermSaveMessage(`保存失败: ${String(err)}`);
    }
  };

  const handleSaveSettings = async (e: React.FormEvent) => {
    e.preventDefault();
    await persistConfig(permissionMode, "basic");
  };

  const handleSelectPermissionMode = (mode: PermissionMode) => {
    if(!phone) setPermissionMode(mode);
    void persistConfig(mode, "perm");
  };

  const handleModelChange = (
    cap: AgentCapability,
    newModel: string,
    isCustomMode: boolean
  ) => {
    const available = settingsEfforts(cap, newModel);
    setCustomInputAgents((prev) => ({ ...prev, [cap.name]: isCustomMode }));
    setSelectionsDraft((prev) => {
      const current = prev[cap.name];
      let nextEffort = current?.effort ?? "";
      if (!nextEffort || !available.includes(nextEffort)) {
        nextEffort =
          available.find((e) => e === "medium" || e === "high") ||
          available[0] ||
          "high";
      }
      return {
        ...prev,
        [cap.name]: {
          model: newModel,
          effort: nextEffort,
          available_efforts: available,
        },
      };
    });
  };

  const handleModelSelectChange = (cap: AgentCapability, value: string) => {
    if (value === CUSTOM_MODEL_SENTINEL) {
      setCustomInputAgents((prev) => ({ ...prev, [cap.name]: true }));
      return;
    }
    handleModelChange(cap, value, false);
  };

  const handleEffortChange = (cap: AgentCapability, newEffort: string) => {
    setSelectionsDraft((prev) => {
      const current = prev[cap.name];
      const model = current?.model ?? cap.models[0] ?? "";
      const available = settingsEfforts(cap, model);
      return {
        ...prev,
        [cap.name]: {
          model,
          effort: newEffort,
          available_efforts: available,
        },
      };
    });
  };

  const handleRouterAgentChange = (newAgent: string) => {
    const cap = capabilities.find((c) => c.name === newAgent);
    const defaultModel =
      newAgent === "DeepSeek" && (!cap || cap.models.includes("deepseek-flash"))
        ? "deepseek-flash"
        : cap?.models[0] || "";
    setCustomRouterModel(false);
    setSemanticRouterDraft((prev) => ({
      ...prev,
      agent: newAgent,
      model: defaultModel,
    }));
  };

  const handleRouterModelSelectChange = (value: string) => {
    if (value === CUSTOM_MODEL_SENTINEL) {
      setCustomRouterModel(true);
      return;
    }
    setCustomRouterModel(false);
    setSemanticRouterDraft((prev) => ({
      ...prev,
      model: value,
    }));
  };

  const handleSaveModels = async (e: React.FormEvent) => {
    e.preventDefault();
    setModelSaveMsg(null);
    setModelSaveError(null);
    setModelWarnings([]);

    const payload = changedModelSelections(capabilities, loadedSelections, selectionsDraft);
    for (const [name, change] of Object.entries(payload)) {
      if (!change.model) {
        setModelSaveError(`${name} 的模型名不能为空`);
        return;
      }
    }

    const srModel = semanticRouterDraft.model.trim();
    if (!srModel) {
      setModelSaveError("路由模型名不能为空");
      return;
    }
    const routerPayload: SemanticRouterConfig = {
      enabled: semanticRouterDraft.enabled,
      agent: semanticRouterDraft.agent,
      model: srModel,
    };

    try {
      const result = await invoke<SaveModelResult>("save_model_settings", {
        revision: modelRevision,
        selections: payload,
        semanticRouter: routerPayload,
        watchdogEnabled: watchdogEnabledDraft,
        llmParserFallbackEnabled: llmParserFallbackDraft,
      });
      applyLoadedPayload(result.payload);
      setModelWarnings(result.warnings);
      setModelSaveMsg("已保存到 agent-roles.json 并立即生效");
    } catch (err) {
      setModelSaveError(`保存失败: ${String(err)}`);
    }
  };

  const addFilesToPending = async (files: FileList | File[]) => {
    if (phone && !phone.chatAttachments) return;
    const composer = phoneComposer.current;
    const arr = Array.from(files);
    if (arr.length === 0) return;
    setSendError(null);

    const added: PendingAttachment[] = [];
    for (const file of arr) {
      try {
        const { base64, dataUrl } = await readFileAsBase64(file);
        const fallbackName =
          file.name && file.name.trim()
            ? file.name.trim()
            : `pasted-${Date.now()}.${
                file.type.split("/")[1]?.replace(/[^a-z0-9]/gi, "") || "png"
              }`;
        const isImg = isImageFileName(fallbackName, file.type);
        added.push({
          tempId: `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
          file_name: fallbackName,
          mime_type: file.type || "application/octet-stream",
          size_bytes: file.size,
          is_image: isImg,
          data_base64: base64,
          preview_url: isImg ? dataUrl : undefined,
        });
      } catch (err) {
        if (composer === phoneComposer.current) setSendError(String(err));
      }
    }
    if (added.length > 0) {
      setPendingFiles((prev) => [...prev, ...added]);
    }
  };

  const handleFileInputChange = (e: React.ChangeEvent<HTMLInputElement>) => {
    if (e.target.files && e.target.files.length > 0) {
      void addFilesToPending(e.target.files);
    }
    e.target.value = "";
  };

  const handlePaste = (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
    const items = e.clipboardData?.items;
    if (!items) return;
    const files: File[] = [];
    for (let i = 0; i < items.length; i += 1) {
      const item = items[i];
      if (item.kind === "file") {
        const f = item.getAsFile();
        if (f) files.push(f);
      }
    }
    if (files.length > 0) {
      e.preventDefault();
      void addFilesToPending(files);
    }
  };

  const handleDragEnter = (e: React.DragEvent<HTMLDivElement>) => {
    e.preventDefault();
    dragDepthRef.current += 1;
    setIsDragging(true);
  };

  const handleDragOver = (e: React.DragEvent<HTMLDivElement>) => {
    e.preventDefault();
  };

  const handleDragLeave = (e: React.DragEvent<HTMLDivElement>) => {
    e.preventDefault();
    dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
    if (dragDepthRef.current === 0) {
      setIsDragging(false);
    }
  };

  const handleDrop = (e: React.DragEvent<HTMLDivElement>) => {
    e.preventDefault();
    dragDepthRef.current = 0;
    setIsDragging(false);
    if (e.dataTransfer?.files && e.dataTransfer.files.length > 0) {
      void addFilesToPending(e.dataTransfer.files);
    }
  };

  const handleOpenFile = React.useCallback(async (filePath: string) => {
    try {
      await invoke("open_attachment", { filePath });
    } catch (err) {
      setSendError(`打开文件失败: ${String(err)}`);
    }
  }, [invoke]);

  const isActiveSessionRunning =
    !isDraftNew &&
    Boolean(
      (activeSession && activeSession.running_count > 0) ||
        activeLiveRuns.length > 0
    );

  const chatUnavailable=(!effectiveAllowedAgents.length && selectedAgent!==null) ||
    !!phone?.tasks && !phone.canChat(isDraftNew,isActiveSessionRunning,selectedAgent===null);
  const recordUnavailable=chatUnavailable && selectedAgent===null;

  async function dictate() {
    if (listening) return;
    const composer = phoneComposer.current;
    setListening(true);
    setSendError(null);
    try {
      const words = await native<string>("voice_input");
      if (words && composer === phoneComposer.current) setInputText(text=>text+words);
    } catch (e) {
      if (composer === phoneComposer.current) setSendError(String(e));
    } finally { setListening(false); }
  }

  const handleSendMessage = async () => {
    if (chatUnavailable || phone?.offline) return;
    if (phone && !phone.chatAttachments && pendingFiles.length) {
      setSendError("当前连接不支持发送附件，请先移除附件再发送。");
      return;
    }
    if (phone && !phone.tasks) {
      if (phone.ready && phone.canControl) setOptions(true);
      else phone.open(phone.canDispatch ? "dispatch" : "connection");
      return;
    }
    const composer = phoneComposer.current;
    const trimmed = inputText.trim();
    if ((!trimmed && pendingFiles.length === 0) || sending) {
      return;
    }
    setSending(true);
    if (phone) {
      editDraft(d=>({...d,sent:Array.from(d.text,()=>true)}));
      setReadingHistory(false);
    }
    setSendError(null);

    const uploads: AttachmentUpload[] = pendingFiles.map((f) => ({
      file_name: f.file_name,
      mime_type: f.mime_type,
      data_base64: f.data_base64,
    }));

    try {
      const result = await invoke<SendMessageResult>("send_chat_message", {
        sessionId: isDraftNew ? null : activeSessionId,
        newSessionTitle: isDraftNew ? draftTitle.trim() || null : null,
        newSessionAllowedAgents: isDraftNew ? effectiveAllowedAgents : null,
        newSessionProjectId: isDraftNew ? draftProjectId : null,
        content: trimmed,
        selectedAgent: multiMode ? "All" : selectedAgent,
        ...(chatOptions && selectedAgent && {
          chatOptions: {
            mode: multiMode==="ReverseSerial" ? "Serial" : multiMode ?? undefined,
            reverse: multiMode==="ReverseSerial" || undefined,
            selections: Object.fromEntries(effectiveAllowedAgents.filter(a=>overrides[a] &&
              (multiMode ? phoneAgents.includes(a) : selectedAgent==="Auto" || selectedAgent===a))
              .map(a=>[a,overrides[a]])),
          },
        }),
        attachments: uploads,
      });
      setSnapshot(result.snapshot);
      const createdHere = phone && isDraftNew && composer === phoneComposer.current;
      editDraft(d => ({
        text: phone ? Array.from(d.text).filter((_,i)=>!d.sent?.[i]).join("") : "",
        files: phone ? d.files.filter(file => !pendingFiles.includes(file)) : [],
      }), createdHere ? "session:" + result.session_id : undefined);
      // Write receipts omit live_runs. Keep other cards until get_snapshot refreshes them.
      if (composer !== phoneComposer.current) return;
      if (isDraftNew) {
        setIsDraftNew(false);
        setActiveSessionId(result.session_id);
        setDraftTitle("");
        if (draftProjectId) {
          setCollapsedProjects((prev) => ({ ...prev, [draftProjectId]: false }));
        }
      }
    } catch (err) {
      if (phone) editDraft(d=>({...d,sent:undefined}));
      if (composer !== phoneComposer.current) return;
      const msg = String(err);
      setSendError(`发送失败: ${msg}`);
    } finally {
      setSending(false);
    }
  };

  const handleConfirmInterrupt = async () => {
    if (!canInterrupt || !activeSessionId || interrupting) return;
    setInterrupting(true);
    setSendError(null);
    try {
      const updated = await invoke<AppSnapshot>("interrupt_session", {
        sessionId: activeSessionId,
      });
      setSnapshot(updated);
      setConfirmInterruptModal(false);
    } catch (err) {
      setSendError(`打断失败: ${String(err)}`);
      setConfirmInterruptModal(false);
    } finally {
      setInterrupting(false);
    }
  };

  const stopQuotaRecovery = async (task: TaskRecord, cancel: boolean) => {
    if (!task.session_id) return;
    if (cancel && !window.confirm("取消任务 " + task.task_id + "？取消后将无法继续该任务的暂停步骤。")) return;
    setSendError(null);
    try {
      const updated = await invoke<AppSnapshot>("stop_quota_recovery", {
        sessionId: task.session_id,
        taskId: task.task_id,
        cancel,
      });
      setSnapshot(updated);
    } catch (err) {
      setSendError(String(err));
    }
  };

  const refreshTakeoverModels = async () => {
    const seq = ++takeoverQuerySeqRef.current;
    setTakeoverModelQuery({ status: "loading", error: null });
    let timeoutId: number | undefined;
    try {
      const timeoutMs = phone ? 45000 : 35000;
      const payload = await Promise.race([
        invoke<ModelSettingsPayload>("get_model_settings", { refresh: true }),
        new Promise<never>((_, reject) => {
          timeoutId = window.setTimeout(
            () => reject(new Error("查询超时，请点击“刷新模型”重试")),
            timeoutMs
          );
        }),
      ]);
      if (seq !== takeoverQuerySeqRef.current) return;
      setModelRevision(payload.revision);
      setCapabilities(payload.capabilities);
      const built = buildEditableSelections(payload.capabilities, payload.selections);
      setLoadedSelections(built);
      if (!showSettings) setSelectionsDraft(built);
      setTakeoverModal((prev) => {
        if (!prev) return null;
        const step = prev.paused.task.steps[prev.paused.failed_step_pos];
        const origModel = step?.agent === prev.agent ? step?.model?.trim() || "" : "";
        const cap = payload.capabilities.find((c) => c.agent === prev.agent);
        const liveModels = takeoverLiveModels(cap);
        const savedModel = built[agentDisplayName(prev.agent)]?.model?.trim() || "";
        let nextModel = prev.model;
        if (!nextModel && !phone && liveModels.length) {
          nextModel =
            (origModel && liveModels.includes(origModel) ? origModel : "") ||
            (savedModel && liveModels.includes(savedModel) ? savedModel : "") ||
            liveModels[0] ||
            "";
        }
        const effectiveModel = nextModel.trim() || origModel || savedModel;
        const available = takeoverLiveEfforts(cap, effectiveModel);
        let nextEffort = prev.effort;
        if (available.length) {
          if (nextEffort && !available.includes(nextEffort)) {
            nextEffort = pickTakeoverDefaultEffort(cap, effectiveModel);
          } else if (!nextEffort && !phone) {
            nextEffort = pickTakeoverDefaultEffort(cap, effectiveModel);
          }
        }
        return { ...prev, model: nextModel, effort: nextEffort };
      });
      setTakeoverModelQuery({ status: "ready", error: null });
    } catch (err) {
      if (seq !== takeoverQuerySeqRef.current) return;
      setTakeoverModelQuery({
        status: "error",
        error: err instanceof Error ? err.message : String(err),
      });
    } finally {
      if (timeoutId !== undefined) window.clearTimeout(timeoutId);
    }
  };

  const handleOpenTakeoverModal = (task: TaskRecord) => {
    const paused = task.paused_state;
    if (!paused) return;
    const step = paused.task.steps[paused.failed_step_pos];
    const originalAgent = step?.agent ?? paused.failed_agent;
    const preferredAgent = effectiveAllowedAgents.includes(originalAgent) ? originalAgent : effectiveAllowedAgents[0];
    if (!preferredAgent) { window.alert("本会话没有可用的接手成员。"); return; }
    setSendError(null);
    const cap = capabilities.find((c) => c.agent === preferredAgent);
    const liveModels = takeoverLiveModels(cap);
    const model =
      (preferredAgent===originalAgent && step?.model?.trim()) ||
      (liveModels.length ? loadedSelections[agentDisplayName(preferredAgent)]?.model || liveModels[0] : "") ||
      "";
    const effort =
      (preferredAgent===originalAgent && (step?.effective_effort || step?.effort.toLowerCase())) ||
      pickTakeoverDefaultEffort(cap, model);
    setTakeoverModal({
      task,
      paused,
      agent: preferredAgent,
      extra: "",
      model,
      effort,
    });
    void refreshTakeoverModels();
  };

  const changeTakeoverConfig = (agent: AgentKind, model?: string) => {
    setTakeoverModal((prev) => {
      if (!prev) return null;
      const step = prev.paused.task.steps[prev.paused.failed_step_pos];
      const cap = capabilities.find((c) => c.agent === agent);
      const liveModels = takeoverLiveModels(cap);
      const origModel = agent === step?.agent ? step?.model?.trim() || "" : "";
      const savedModel = loadedSelections[agentDisplayName(agent)]?.model?.trim() || "";
      const defaultForAgent =
        origModel ||
        (liveModels.length
          ? (savedModel && liveModels.includes(savedModel) ? savedModel : liveModels[0])
          : "");
      const nextModel = model !== undefined ? model : phone ? "" : defaultForAgent;
      const effectiveModel = nextModel.trim() || origModel || savedModel;
      const available = takeoverLiveEfforts(cap, effectiveModel);
      const effort =
        !nextModel && phone && !prev.effort
          ? ""
          : available.includes(prev.effort)
          ? prev.effort
          : available.length
          ? pickTakeoverDefaultEffort(cap, effectiveModel)
          : "";
      return { ...prev, agent, model: nextModel, effort };
    });
  };

  const handleConfirmTakeover = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!canTakeover || !takeoverModal || !activeSessionId || submittingTakeover) return;
    if (takeoverModal.task.session_id !== activeSessionId) {
      setSendError("当前会话已切换，请关闭弹窗后重新确认。");
      return;
    }
    setSubmittingTakeover(true);
    setSendError(null);
    try {
      const updated = await invoke<AppSnapshot>("takeover_paused_task", {
        sessionId: takeoverModal.task.session_id,
        taskId: takeoverModal.task.task_id,
        target: takeoverModal.task.target,
        agent: takeoverModal.agent,
        modelOverride: takeoverModal.model.trim() || null,
        effortOverride: takeoverModal.effort.trim() || null,
        extraInstruction: phone ? takeoverModal.extra.trim() || null : null,
      });
      setSnapshot(updated);
      closeTakeoverModal();
      window.alert("已提交 " + takeoverModal.task.task_id + " 的接手请求，请在原会话查看排队或执行进度。");
    } catch (err) {
      window.alert("接手失败，请核对任务状态和接手配置。\n" + String(err));
      setSendError(`接手失败: ${String(err)}`);
    } finally {
      setSubmittingTakeover(false);
    }
  };

  const handleInputKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
      e.preventDefault();
      void handleSendMessage();
    }
  };

  const pollerHealthy =
    snapshot &&
    !snapshot.poller_status.includes("失败") &&
    !snapshot.poller_status.includes("未配置");

  const renderSessionItem = (sess: Session, nested: boolean) => {
    const unread = alerts.unread.filter(t => t.session === sess.id).length;
    const isSelected = !showSettings && !isDraftNew && activeSessionId === sess.id;
    const hasPendingApproval = liveRuns.some(
      (r) => r.session_id === sess.id && Boolean(r.pending_approval)
    );
    return (
      <div
        key={sess.id}
        className={`ag-session-item ${nested ? "ag-session-item-nested" : ""} ${
          isSelected ? "ag-session-item-active" : ""
        }`}
        onClick={() => handleSelectSession(sess.id)}
        role="button"
        tabIndex={0}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            handleSelectSession(sess.id);
          }
        }}
      >
        {matches && sess.project_id && projectById[sess.project_id] &&
          <small className="ag-project-name">{projectById[sess.project_id].name}</small>}
        <div className="ag-session-row1">
          {unread > 0 && <span className="ag-approval-dot-tag">{unread} 未读</span>}
          <span className="ag-session-title" title={sess.title}>
            {sess.title}
          </span>
          <span className="ag-session-time">
            {formatShortTime(sess.updated_at)}
          </span>
        </div>
        <div className="ag-session-row2">
          <div className="ag-session-agents">
            {sessionAgents(sess).map(
              (a) => (
                <span
                  key={a}
                  className="ag-mini-pill"
                  style={{
                    color: MEMBER_META[a].color,
                    backgroundColor: MEMBER_META[a].tint,
                  }}
                >
                  {agentShortBadge(a)}
                </span>
              )
            )}
            {hasPendingApproval ? (
              <span className="ag-approval-dot-tag">待批准</span>
            ) : (
              sess.running_count > 0 && (
                <span className="ag-running-tag">
                  <span className="ag-running-dot" />
                  运行中{sess.running_count > 1 ? ` (${sess.running_count})` : ""}
                </span>
              )
            )}
            {(sess.queued_count ?? 0) > 0 && (
              <span className="ag-queued-tag">
                排队中 ({sess.queued_count})
              </span>
            )}
            {pausedSessionIds.has(sess.id) && (
              <span className="ag-paused-tag">{pausedSessionIds.get(sess.id)}</span>
            )}
          </div>
          <div className="ag-session-item-actions">
            <button
              type="button"
              className="ag-session-icon-btn"
              title="更改所属项目"
              onClick={(e) => {
                e.stopPropagation();
                setMoveSessionModal(sess);
              }}
            >
              {phone ? <Icon name="folder"/> : "📁"}
            </button>
            <button
              type="button"
              className="ag-session-delete"
              title="删除会话"
              onClick={(e) => {
                e.stopPropagation();
                setConfirmDeleteSession(sess);
              }}
            >
              ×
            </button>
          </div>
        </div>
      </div>
    );
  };

  const renderProcessEventRow = (ev: ProcessEvent, keyPrefix: string, alwaysShowDetail: boolean) => {
    const detailKey = `${keyPrefix}-${ev.id}`;
    const hasDetail = Boolean(ev.detail && ev.detail.trim() && ev.detail.trim() !== ev.title.trim());
    const expanded = alwaysShowDetail || Boolean(expandedLiveDetails[detailKey]);
    const durText = formatDurationMs(ev.duration_ms);

    return (
      <div key={detailKey} className="ag-step-item">
        <div
          className={`ag-step-row ${hasDetail && !alwaysShowDetail ? "ag-step-row-clickable" : ""}`}
          onClick={() => {
            if (hasDetail && !alwaysShowDetail) {
              setExpandedLiveDetails((prev) => ({
                ...prev,
                [detailKey]: !prev[detailKey],
              }));
            }
          }}
        >
          <span className={`ag-step-icon ag-step-icon-${ev.kind.toLowerCase()}`}>
            {processKindIcon(ev.kind)}
          </span>
          <span className="ag-step-title" title={ev.title}>
            {ev.title}
          </span>
          <span className="ag-step-meta">
            {durText && <span className="ag-step-dur">{durText}</span>}
            {ev.status === "Running" ? (
              <span className="ag-step-spinner" title="进行中" />
            ) : ev.status === "Done" ? (
              <span className="ag-step-ok" title="完成">✓</span>
            ) : ev.status === "Denied" ? (
              <span className="ag-step-denied" title="已拒绝">已拒绝</span>
            ) : (
              <span className="ag-step-err" title="出错">!</span>
            )}
          </span>
        </div>
        {hasDetail && expanded &&
          (ev.kind === "Thinking" ? (
            <div className="ag-step-detail ag-step-detail-thinking">
              <MarkdownView content={ev.detail ?? ""} compact />
            </div>
          ) : (
            <pre className="ag-step-detail">{ev.detail}</pre>
          ))}
      </div>
    );
  };

  const historyRows = useMemo(() => showSettings ? null : messages.map((msg) => {
      const meta = MEMBER_META[msg.sender] ?? MEMBER_META.Muse;
      if (msg.is_status) {
        return (
          <div key={msg.id} data-alert-message={msg.id} className="ag-status-line">
            <span
              className="ag-status-badge"
              style={{
                color: meta.color,
                backgroundColor: meta.tint,
              }}
            >
              {meta.name}
            </span>
            <span className="ag-status-content">{msg.content}</span>
            <span className="ag-status-time">
              {formatShortTime(msg.timestamp)}
            </span>
          </div>
        );
      }

      const isMe = msg.sender === "Me";
      const atts = msg.attachments ?? [];
      const imgAtts = atts.filter((a) => a.is_image);
      const fileAtts = atts.filter((a) => !a.is_image);
      const hiddenImageKeys = collectHiddenImageKeys(atts);
      const displayContent = formatDisplayMessageContent(msg.content, hiddenImageKeys);
      const procEvents = msg.process_events?.filter(knownProcessEvent) ?? [];
      const isProcExpanded = Boolean(expandedProcessMsgs[msg.id]);

      return (
        <div
          key={msg.id}
          data-alert-message={msg.id}
          className={`ag-msg-row ${isMe ? "ag-msg-row-me" : ""}`}
        >
          {!isMe && (
            <div
              className="ag-avatar"
              style={{
                color: meta.color,
                backgroundColor: meta.tint,
                borderColor: `${meta.color}33`,
              }}
              title={meta.name}
            >
              {meta.badge}
            </div>
          )}
          <div className={`ag-msg-col ${isMe ? "ag-msg-col-me" : ""}`}>
            <div
              className={`ag-msg-head ${isMe ? "ag-msg-head-me" : ""}`}
            >
              <span className="ag-msg-sender">{meta.name}</span>
              {msg.is_queued && (
                <span className="ag-queued-pill">[排队中]</span>
              )}
              <span className="ag-msg-time" title={msg.timestamp}>{phone ? formatShortTime(msg.timestamp) : msg.timestamp}</span>
            </div>
            {displayContent && (
              <div
                className={`ag-bubble ${
                  isMe ? "ag-bubble-me" : "ag-bubble-other"
                }`}
              >
                <MarkdownView
                  content={displayContent}
                  hiddenImageKeys={hiddenImageKeys}
                />
              </div>
            )}
            {canOpenFiles && imgAtts.length > 0 && (
              <div className="ag-att-images">
                {imgAtts.map((att) => {
                  const url = imageUrls[att.file_path];
                  return (
                    <button
                      key={att.id}
                      type="button"
                      className="ag-img-thumb-btn"
                      title={`${att.file_name}（点击放大）`}
                      onClick={() => {
                        if (url) {
                          setLightboxAtt({
                            fileName: att.file_name,
                            filePath: att.file_path,
                            url,
                          });
                        } else {
                          void handleOpenFile(att.file_path);
                        }
                      }}
                    >
                      {url ? (
                        <img
                          src={url}
                          alt={att.file_name}
                          className="ag-img-thumb"
                        />
                      ) : (
                        <div className="ag-img-placeholder">
                          {att.file_name}
                        </div>
                      )}
                    </button>
                  );
                })}
              </div>
            )}
            {canOpenFiles && fileAtts.length > 0 && (
              <div className="ag-att-files">
                {fileAtts.map((att) => (
                  <button
                    key={att.id}
                    type="button"
                    className="ag-file-card"
                    title={`点击打开：${att.file_path}`}
                    onClick={() => void handleOpenFile(att.file_path)}
                  >
                    <span className="ag-file-icon">📄</span>
                    <span className="ag-file-meta">
                      <span className="ag-file-name">
                        {att.file_name}
                      </span>
                      <span className="ag-file-size">
                        {formatFileSize(att.size_bytes)}
                      </span>
                    </span>
                  </button>
                ))}
              </div>
            )}

            {/* Completed Expandable Thinking / Process Chain (collapsed by default) */}
            {procEvents.length > 0 && (
              <div className="ag-process-accordion">
                <button
                  type="button"
                  className="ag-process-toggle"
                  onClick={() =>
                    setExpandedProcessMsgs((prev) => ({
                      ...prev,
                      [msg.id]: !prev[msg.id],
                    }))
                  }
                >
                  <span>
                    思考过程（
                    {msg.process_duration_secs !== undefined &&
                    msg.process_duration_secs !== null
                      ? `用时 ${msg.process_duration_secs} 秒 · `
                      : ""}
                    {procEvents.length} 步）
                  </span>
                  <span className="ag-process-arrow">
                    {isProcExpanded ? "▾" : "▸"}
                  </span>
                </button>
                {isProcExpanded && (
                  <div className="ag-process-body">
                    {procEvents.map((ev) => (
                      <div
                        key={`${msg.id}-${ev.id}`}
                        className="ag-proc-detail-item"
                      >
                        <div className="ag-proc-detail-head">
                          <span className="ag-proc-kind-tag">
                            {processKindIcon(ev.kind)}{" "}
                            {processKindLabel(ev.kind)}
                          </span>
                          <span className="ag-proc-title">
                            {ev.title}
                          </span>
                          <span className="ag-proc-right">
                            {formatDurationMs(ev.duration_ms) && (
                              <span className="ag-step-dur">
                                {formatDurationMs(ev.duration_ms)}
                              </span>
                            )}
                            <span
                              className={`ag-proc-status ag-proc-status-${ev.status.toLowerCase()}`}
                            >
                              {processStatusLabel(ev.status)}
                            </span>
                          </span>
                        </div>
                        {ev.detail &&
                          ev.detail.trim() &&
                          ev.detail.trim() !== ev.title.trim() &&
                          (ev.kind === "Thinking" || ev.kind === "ToolCall" ? (
                            <div
                              className={`ag-step-detail ${
                                ev.kind === "Thinking"
                                  ? "ag-step-detail-thinking"
                                  : ""
                              }`}
                            >
                              <MarkdownView
                                content={ev.detail}
                                compact
                              />
                            </div>
                          ) : (
                            <pre className="ag-step-detail">
                              {ev.detail}
                            </pre>
                          ))}
                      </div>
                    ))}
                  </div>
                )}
              </div>
            )}
          </div>
        </div>
      );
    }), [showSettings, messages, expandedProcessMsgs, imageUrls, handleOpenFile, canOpenFiles]);

  const takeoverCap = capabilities.find((c) => c.agent === takeoverModal?.agent);
  const takeoverModels = takeoverLiveModels(takeoverCap);
  const pausedStep = takeoverModal?.paused.task.steps[takeoverModal.paused.failed_step_pos];
  const originalModel = pausedStep?.agent === takeoverModal?.agent ? pausedStep?.model?.trim() ?? "" : "";
  const takeoverDefaultModel = takeoverModal
    ? loadedSelections[agentDisplayName(takeoverModal.agent)]?.model?.trim() || ""
    : "";
  const effectiveTakeoverModel =
    takeoverModal?.model.trim() || originalModel || takeoverDefaultModel;
  const takeoverEfforts = takeoverLiveEfforts(takeoverCap, effectiveTakeoverModel);
  const takeoverNotice = takeoverModal
    ? takeoverQueryNotice(
        agentDisplayName(takeoverModal.agent),
        takeoverCap,
        takeoverModelQuery.status,
        takeoverModelQuery.error
      )
    : null;
  const takeoverOtherNotice = takeoverModal
    ? takeoverOtherAgentsNotice(
        effectiveAllowedAgents,
        takeoverModal.agent,
        capabilities,
        takeoverModelQuery.status
      )
    : null;

  return (
    <div {...swipe} className={phone?"ag-shell phone-workspace"+(!phone.tasks?" view-only":"")+(sidebar?" show-projects":""):"ag-shell"}>
      {phone && <PhoneBar phone={phone} settings={showSettings} expanded={options}
        title={phone.ready && activeSession?.title || "Harness"}
        menu={openDrawer}
        toggle={()=>showSettings ? handleToggleSettings() : phone.ready && phone.canControl ? setOptions(!options) : phone.open("connection")}
        create={()=>handleStartNewDraft()} />}
      {phone?.offline&&<div role="status">{phone.status}，草稿已保留</div>}
      {phone&&!phone.offline&&syncError&&<div role="alert">{syncError} <button onClick={()=>{setShowSettings(false);setOptions(false);phone.open("connection")}}>查看连接</button></div>}
      {phone && sidebar && <button className="phone-shade" aria-label="收起菜单" onClick={()=>setSidebar(false)} />}
      {/* Left Sidebar (Antigravity-inspired Projects + Conversations) */}
      {(!phone || sidebar)&&<aside className="ag-sidebar" aria-label={phone?"侧边栏":undefined}>
        <div className="ag-sidebar-top">
          <div className="ag-brand">
            <span className="ag-brand-mark">H</span>
            <span className="ag-brand-name">Harness</span>
            {phone && <button autoFocus className="phone-close" aria-label="关闭菜单" onClick={()=>setSidebar(false)}><Icon name="close"/></button>}
            {permissionMode === "AskApproval" && (
              <span
                className="ag-perm-badge"
                title="全局权限：请求申请（敏感操作前询问批准）"
              >
                审批
              </span>
            )}
          </div>
          {(!phone || phone.composer) && <button
            type="button"
            className={`ag-new-chat-btn ${
              isDraftNew && !draftProjectId && !showSettings ? "ag-new-chat-btn-active" : ""
            }`}
            onClick={() => handleStartNewDraft(null)}
          >
            <span className="ag-plus">＋</span>
            <span>新建对话</span>
          </button>}
          {phone?.ready && <input type="search" className="phone-search" aria-label="搜索对话"
            placeholder="搜索对话或项目" value={search} onChange={e=>setSearch(e.target.value)} />}
        </div>

        <div className="ag-sidebar-scroll" key={matches ? "search" : "browse"}
          onScroll={phone && !matches ? event=>{
            const {scrollTop,clientHeight,scrollHeight}=event.currentTarget;
            if(scrollTop>0 && scrollTop+clientHeight>=scrollHeight-40 && visibleUncategorizedCount<uncategorizedSessions.length)
              setVisibleUncategorizedCount(Math.min(visibleUncategorizedCount+10,uncategorizedSessions.length));
          } : undefined}>
          {matches ? <>
            <div className="phone-results" role="status">{matches.length ? `找到 ${matches.length} 条对话` : "没有匹配的对话"}</div>
            {matches.map(s => renderSessionItem(s, false))}
          </> : <>
          {phone && <PhoneLinks phone={phone} close={()=>setSidebar(false)} settings={showSettings} toggleSettings={handleToggleSettings}/>}
          {(!phone || phone.ready) && <>
          {/* Projects Section */}
          <div className="ag-sidebar-section">
            <div className="ag-section-head">
              <span className="ag-section-label">项目列表</span>
              <button
                type="button"
                className="ag-section-add-btn"
                title="添加本地文件夹为项目"
                onClick={() => void handlePickProjectFolder()}
              >
                ＋ 添加
              </button>
            </div>
            {projectError && <div className="ag-project-err">{projectError}</div>}
            {projects.length === 0 ? (
              <div className="ag-projects-empty">
                尚未添加项目文件夹
              </div>
            ) : (
              <div className="ag-projects-list">
                {projects.map((proj) => {
                  const isCollapsed = Boolean(collapsedProjects[proj.id]);
                  const projSessions = sessionsByProject[proj.id] ?? [];
                  return (
                    <div key={proj.id} className="ag-project-group">
                      <div
                        className="ag-project-row"
                        onClick={() =>
                          setCollapsedProjects((prev) => ({
                            ...prev,
                            [proj.id]: !prev[proj.id],
                          }))
                        }
                        title={proj.path}
                        role="button"
                        tabIndex={0}
                        onKeyDown={(e) => {
                          if (e.key === "Enter" || e.key === " ") {
                            e.preventDefault();
                            setCollapsedProjects((prev) => ({
                              ...prev,
                              [proj.id]: !prev[proj.id],
                            }));
                          }
                        }}
                      >
                        <span className="ag-project-chevron">
                          {isCollapsed ? "▸" : "▾"}
                        </span>
                        <span className="ag-project-folder">{phone ? <Icon name="folder"/> : "📁"}</span>
                        <span className="ag-project-name">{proj.name}</span>
                        <span className="ag-project-count">
                          {projSessions.length}
                        </span>
                        <div
                          className="ag-project-actions"
                          onClick={(e) => e.stopPropagation()}
                        >
                          <button
                            type="button"
                            className="ag-proj-action-btn"
                            title={`在「${proj.name}」中新建对话`}
                            onClick={() => {
                              setCollapsedProjects((prev) => ({
                                ...prev,
                                [proj.id]: false,
                              }));
                              handleStartNewDraft(proj.id);
                            }}
                          >
                            ＋
                          </button>
                          <button
                            type="button"
                            className="ag-proj-action-btn"
                            title="重命名项目"
                            onClick={() =>
                              setRenameProjectModal({ project: proj, name: proj.name })
                            }
                          >
                            ✎
                          </button>
                          <button
                            type="button"
                            className="ag-proj-action-btn ag-proj-action-del"
                            title="从列表移除项目（不删除磁盘文件）"
                            onClick={() => setConfirmDeleteProject(proj)}
                          >
                            ×
                          </button>
                        </div>
                      </div>
                      {!isCollapsed && (
                        <ProjectSessions sessions={projSessions} renderItem={renderSessionItem} />
                      )}
                    </div>
                  );
                })}
              </div>
            )}
          </div>

          {/* Uncategorized Conversations Section */}
          <div className="ag-sidebar-section">
            <div className="ag-section-head">
              <span className="ag-section-label">会话列表</span>
              <span className="ag-section-count">{uncategorizedSessions.length}</span>
            </div>
            <div className="ag-session-list" onScroll={phone ? undefined : (event) => {
              const { scrollTop, clientHeight, scrollHeight } = event.currentTarget;
              const previousTop = lastUncategorizedScrollTop.current;
              lastUncategorizedScrollTop.current = scrollTop;
              if (scrollHeight > clientHeight && scrollTop > previousTop &&
                  scrollTop + clientHeight >= scrollHeight - 40 &&
                  visibleUncategorizedCount < uncategorizedSessions.length) {
                setVisibleUncategorizedCount(Math.min(visibleUncategorizedCount + 10, uncategorizedSessions.length));
              }
            }}>
              {uncategorizedSessions.length === 0 ? (
                <div className="ag-sidebar-empty">
                  {sessions.length === 0 ? (
                    <>
                      暂无历史对话
                      <div className="ag-sidebar-empty-sub">
                        发送第一条消息后自动保存在这里
                      </div>
                    </>
                  ) : (
                    <div className="ag-sidebar-empty-sub">暂无未归属项目的会话</div>
                  )}
                </div>
              ) : (
                uncategorizedSessions.slice(0, visibleUncategorizedCount).map((sess) => renderSessionItem(sess, false))
              )}
              {phone && visibleUncategorizedCount<uncategorizedSessions.length &&
                <button type="button" className="ag-section-add-btn"
                  onClick={()=>setVisibleUncategorizedCount(visibleUncategorizedCount+10)}>更多对话</button>}
            </div>
          </div>
          </>}
          </>}
        </div>

        {(!phone || phone.ready) && <div className="ag-sidebar-footer">
          <div
            className="ag-poller-pill"
            title={
              snapshot
                ? `${snapshot.poller_status}${
                    snapshot.last_poll_at ? ` · 上次检查 ${snapshot.last_poll_at}` : ""
                  }`
                : "加载中..."
            }
          >
            <span
              className={`ag-status-dot ${
                pollerHealthy ? "ag-status-dot-ok" : "ag-status-dot-warn"
              }`}
            />
            <span className="ag-poller-text">
              {snapshot ? snapshot.poller_status : "加载中..."}
            </span>
          </div>
          <button
            type="button"
            className={`ag-footer-settings-btn ${
              showSettings ? "ag-footer-settings-btn-active" : ""
            }`}
            hidden={!!phone} onClick={handleToggleSettings}
          >
            {showSettings ? "返回对话" : "设置"}
          </button>
        </div>}
      </aside>}

      {/* Main Workspace */}
      <div
        className="ag-main"
        onDragEnter={handleDragEnter}
        onDragOver={handleDragOver}
        onDragLeave={handleDragLeave}
        onDrop={handleDrop}
      >
        {/* Top Bar */}
        {phone && options && <button className="phone-shade options-shade" aria-label="收起派发选项" onClick={()=>setOptions(false)}/>}
        <header className="ag-topbar" hidden={!!phone && !options}>
          <div className="ag-topbar-info">
            {phone && options && <ChatOptions phone={phone} close={()=>setOptions(false)}
              allowed={effectiveAllowedAgents} target={selectedAgent} mode={multiMode}
              select={(agent,mode)=>{setSelectedAgent(agent);setChatMode(mode)}}
              supported={chatOptions} capabilities={capabilities} defaults={loadedSelections}
              overrides={overrides} change={setOverrides} loading={loadingCaps}
              error={modelSaveError} reload={()=>void loadModelSettings(true)}/>}
            {showSettings ? (
              <div className="ag-topbar-title">设置</div>
            ) : isDraftNew ? (
              <div className="ag-draft-header" hidden={!!phone && !phone.tasks}>
                <input
                  type="text"
                  className="ag-draft-title-input"
                  value={draftTitle}
                  onChange={(e) => setDraftTitle(e.target.value)}
                  placeholder={phone ? "对话标题（可选）" : "新对话标题（可空，默认取首条消息前 20 字）"}
                />
                <div className="ag-draft-project">
                  <span className="ag-draft-agents-label">项目：</span>
                  <select
                    className="ag-draft-project-select"
                    value={draftProjectId ?? ""}
                    onChange={(e) =>
                      setDraftProjectId(e.target.value ? e.target.value : null)
                    }
                  >
                    <option value="">无（普通会话）</option>
                    {projects.map((p) => (
                      <option key={p.id} value={p.id}>
                        📁 {p.name}
                      </option>
                    ))}
                  </select>
                </div>
                <div className="ag-draft-agents">
                  <span className="ag-draft-agents-label">准入：</span>
                  {(phone ? phoneAgents : ALL_AGENTS).map((a) => {
                    const checked = draftAllowed.includes(a);
                    const meta = MEMBER_META[a];
                    return (
                      <button
                        key={a}
                        type="button"
                        className={`ag-agent-toggle ${checked ? "ag-agent-toggle-on" : ""}`}
                        aria-pressed={checked}
                        style={
                          checked && !phone
                            ? {
                                borderColor: meta.color,
                                color: meta.color,
                                backgroundColor: meta.tint,
                              }
                            : undefined
                        }
                        onClick={() => handleToggleDraftAgent(a)}
                      >
                        {checked ? "✓ " : ""}
                        {agentDisplayName(a)}
                      </button>
                    );
                  })}
                </div>
              </div>
            ) : activeSession ? (
              <div className="ag-active-header">
                <h1 className="ag-topbar-title" title={activeSession.title}>
                  {activeSession.title}
                </h1>
                <button
                  type="button"
                  disabled={phone && !phone.tasks}
                  className={`ag-project-chip ${
                    activeSessionProject ? "ag-project-chip-bound" : ""
                  }`}
                  title={
                    activeSessionProject
                      ? `工作目录：${activeSessionProject.path}（点击更改归属）`
                      : "未归属项目（点击绑定到项目）"
                  }
                  onClick={() => setMoveSessionModal(activeSession)}
                >
                  📁 {activeSessionProject ? activeSessionProject.name : "未归属项目"}
                </button>
                <div className="ag-header-badges">
                  <span className="ag-header-agent-pill" aria-live="polite" title="当前执行请求配置；实际模型标识以 CLI 审计结果为准">
                    {activeLiveRuns.length > 0
                      ? activeLiveRuns.map((r) => `${agentDisplayName(r.agent)} / ${r.model || "CLI 默认模型"} / ${r.effort || "默认强度"}`).join(" · ")
                      : activeSession.last_execution || "未执行"}
                  </span>
                  {effectiveAllowedAgents.map((a) => (
                    <span
                      key={a}
                      className="ag-header-agent-pill"
                      style={{
                        color: MEMBER_META[a].color,
                        backgroundColor: MEMBER_META[a].tint,
                      }}
                    >
                      {agentDisplayName(a)}
                    </span>
                  ))}
                  {activeSession.running_count > 0 && (
                    <span className="ag-running-tag">
                      <span className="ag-running-dot" />
                      运行中
                      {activeSession.running_count > 1
                        ? ` (${activeSession.running_count})`
                        : ""}
                    </span>
                  )}
                  {(activeSession.queued_count ?? 0) > 0 && (
                    <span className="ag-queued-tag">
                      排队中 ({activeSession.queued_count})
                    </span>
                  )}
                </div>
              </div>
            ) : (
              <div className="ag-topbar-title">Harness</div>
            )}
          </div>

          <button
            type="button"
            className="ag-btn-ghost"
            hidden={!!phone} onClick={handleToggleSettings}
          >
            {showSettings ? "收起设置" : "设置"}
          </button>
        </header>

        {/* Settings Panel */}
        {showSettings ? (
          <div className="ag-settings-page">
            <div className="ag-settings-container">
              <div className="ag-card">
                <div className="section-title">应用更新</div>
                <div className="form-actions">
                  <button type="button" className="ag-btn-primary" disabled={updateBusy}
                    onClick={() => void checkForUpdates()}>
                    {updateBusy ? "更新处理中…" : "检查更新"}
                  </button>
                  <span role="status" aria-live="polite">{updateMessage}</span>
                </div>
              </div>
              <form className="ag-card" onSubmit={handleSaveSettings}>
                <div className="section-title">基础设置</div>
                {phone&&<p>已保存的密码和密钥以圆点显示。保留圆点可沿用原值，输入新值可替换，清空可删除。</p>}
                <label><input type="checkbox" checked={phone?phone.alerts:alerts.enabled}
                  onChange={e => phone?phone.notify(e.target.checked):alerts.toggle(e.target.checked)} /> 任务系统通知和未读角标</label>
                <div className="form-row">
                  <label htmlFor="gmail-account">Gmail 账号</label>
                  <input
                    id="gmail-account"
                    type="email"
                    value={gmailAccount}
                    onChange={(e) => { if(phone) edited.current.add("gmail_account"); setGmailAccount(e.target.value); }}
                    placeholder="you@gmail.com"
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="done-recipients">DONE 收件人</label>
                  <input id="done-recipients" value={doneRecipients ?? ""}
                    onChange={e => { if(phone) edited.current.add("done_recipients"); setDoneRecipients(e.target.value); }}
                    placeholder="多个邮箱用逗号分隔，留空按原邮件回复" />
                </div>
                <div className="form-row">
                  <label htmlFor="gmail-pw">Gmail 应用专用密码</label>
                  <input
                    id="gmail-pw"
                    type="password"
                    value={gmailPassword}
                    onChange={(e) => { if(phone) edited.current.add("gmail_app_password"); setGmailPassword(e.target.value); }}
                    placeholder="16 位应用专用密码"
                  />
                </div>
                {!phone && <div className="form-row">
                  <label htmlFor="ds-key">DeepSeek API key（邮件与语义路由）</label>
                  <input
                    id="ds-key"
                    type="password"
                    value={deepseekKey}
                    onChange={(e) => { if(phone) edited.current.add("deepseek_api_key"); setDeepseekKey(e.target.value); }}
                    placeholder="sk-..."
                  />
                </div>}
                <div className="form-row">
                  <label htmlFor="poll-interval">轮询间隔（秒）</label>
                  <input
                    id="poll-interval"
                    type="number"
                    min={5}
                    value={pollInterval}
                    onChange={(e) => { if(phone) edited.current.add("poll_interval_secs"); setPollInterval(Number(e.target.value)); }}
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="ctx-max-msgs">共享上下文消息条数上限（默认 100）</label>
                  <input
                    id="ctx-max-msgs"
                    type="number"
                    min={10}
                    max={1000}
                    value={contextMaxMessages}
                    onChange={(e) => { if(phone) edited.current.add("context_max_messages"); setContextMaxMessages(Number(e.target.value)); }}
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="ctx-max-kb">共享上下文大小上限（KB，默认 200，最高 300）</label>
                  <input
                    id="ctx-max-kb"
                    type="number"
                    min={16}
                    max={300}
                    value={contextMaxKb}
                    onChange={(e) => { if(phone) edited.current.add("context_max_kb"); setContextMaxKb(Number(e.target.value)); }}
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="ctx-quota-pct">模型上下文配额比例（%，默认 50，范围 5–90）</label>
                  <input
                    id="ctx-quota-pct"
                    type="number"
                    min={5}
                    max={90}
                    value={contextQuotaPercent}
                    onChange={(e) => { if(phone) edited.current.add("context_quota_percent"); setContextQuotaPercent(Number(e.target.value)); }}
                  />
                </div>
                <div className="form-actions">
                  <button type="submit" className="ag-btn-primary">
                    保存基础设置
                  </button>
                  {saveMessage && <span className="save-msg">{saveMessage}</span>}
                </div>
              </form>

              <MobileAccessSettings remoteInvoke={phone?.invoke} canPair={phone?.tasks}/>
              <CodexAccountsSettings remoteInvoke={phone?.invoke}/>

              {/* Global Permission Settings Card */}
              <div className="ag-card">
                <div className="section-title">执行权限（全局）</div>
                <div className="ag-perm-grid">
                  <button
                    type="button"
                    className={`ag-perm-option ${
                      permissionMode === "FullControl" ? "ag-perm-option-active" : ""
                    }`}
                    onClick={() => handleSelectPermissionMode("FullControl")}
                  >
                    <div className="ag-perm-option-head">
                      <span className="ag-perm-radio">
                        {permissionMode === "FullControl" ? "●" : "○"}
                      </span>
                      <span className="ag-perm-option-title">完全控制（默认）</span>
                    </div>
                    <div className="ag-perm-option-desc">
                      Agent 直接执行文件读写与终端命令，不中途停下来询问。
                    </div>
                  </button>

                  <button
                    type="button"
                    className={`ag-perm-option ${
                      permissionMode === "AskApproval" ? "ag-perm-option-active" : ""
                    }`}
                    onClick={() => handleSelectPermissionMode("AskApproval")}
                  >
                    <div className="ag-perm-option-head">
                      <span className="ag-perm-radio">
                        {permissionMode === "AskApproval" ? "●" : "○"}
                      </span>
                      <span className="ag-perm-option-title">请求申请</span>
                    </div>
                    <div className="ag-perm-option-desc">
                      Agent 执行写文件、跑命令等敏感操作前会在聊天流里弹出批准/拒绝按钮，等你决定后再继续；拒绝则跳过该操作。
                    </div>
                  </button>
                </div>

                <div className="ag-perm-mapping-note">
                  <div>各 CLI 权限机制映射（全局生效）：</div>
                  <ul>
                    <li>
                      <strong>Gemini (agy)</strong>：完全控制使用{" "}
                      <code>--dangerously-skip-permissions</code>；请求申请使用{" "}
                      <code>agy acp</code> 标准权限协商（<code>session/request_permission</code>）。
                    </li>
                    <li>
                      <strong>GPT (codex)</strong>：完全控制使用{" "}
                      <code>exec --approve-for-me</code>；请求申请使用{" "}
                      <code>app-server --stdio</code>（<code>approvalPolicy: untrusted</code> +{" "}
                      <code>workspace-write</code> 沙箱）。
                    </li>
                  </ul>
                </div>
                {permSaveMessage && (
                  <div className="save-msg" style={{ marginTop: 8 }}>
                    {permSaveMessage}
                  </div>
                )}
              </div>

              <form className="ag-card" onSubmit={handleSaveModels}>
                <div className="model-header">
                  <div className="section-title">
                    模型配置（模型 + 推理强度）
                    {loadingCaps && (
                      <span className="model-loading">
                        （正在查询各工具支持的模型与档位...）
                      </span>
                    )}
                  </div>
                  {rolesFilePath && (
                    <span className="roles-path" title={rolesFilePath}>
                      数据源：{rolesFilePath}
                    </span>
                  )}
                </div>

                <div className="model-agents-list">
                  {capabilities.filter(cap=>ALL_AGENTS.includes(cap.agent)).map((cap) => {
                    const sel = selectionsDraft[cap.name];
                    const modelVal = sel?.model ?? "";
                    const isInList = cap.models.includes(modelVal);
                    const isCustom =
                      Boolean(customInputAgents[cap.name]) ||
                      (Boolean(modelVal) && !isInList);
                    const selectVal = isCustom ? CUSTOM_MODEL_SENTINEL : modelVal;
                    const availableEfforts = settingsEfforts(
                      cap,
                      modelVal
                    );
                    const effortVal =
                      sel?.effort && availableEfforts.includes(sel.effort)
                        ? sel.effort
                        : availableEfforts[0] ?? "";

                    return (
                      <div key={cap.name} className="model-agent-row">
                        <div className="model-pair-line">
                          <span className="model-agent-name">{cap.name}</span>
                          <div className="model-field">
                            <label className="slot-label">
                              模型（共 {cap.models.length} 个可用）
                            </label>
                            <select
                              className="slot-select"
                              value={selectVal}
                              onChange={(e) =>
                                handleModelSelectChange(cap, e.target.value)
                              }
                            >
                              {cap.models.map((m) => (
                                <option key={m} value={m}>
                                  {m}
                                </option>
                              ))}
                              <option value={CUSTOM_MODEL_SENTINEL}>
                                手动输入其他模型...
                              </option>
                            </select>
                            {isCustom && (
                              <input
                                type="text"
                                className="slot-input custom-model-input"
                                value={modelVal}
                                onChange={(e) =>
                                  handleModelChange(cap, e.target.value, true)
                                }
                                placeholder="输入自定义模型名"
                              />
                            )}
                          </div>
                          <div className="effort-field">
                            <label className="slot-label">推理强度</label>
                            <select
                              className="slot-select"
                              value={effortVal}
                              onChange={(e) =>
                                handleEffortChange(cap, e.target.value)
                              }
                            >
                              {availableEfforts.map((eff) => (
                                <option key={eff} value={eff}>
                                  {formatEffortLabel(cap.name, eff)}
                                </option>
                              ))}
                            </select>
                          </div>
                        </div>

                        <div className="available-models-chips">
                          {cap.models.map((m) => {
                            const selected = !isCustom && modelVal === m;
                            return (
                              <button
                                key={m}
                                type="button"
                                className={`model-chip ${
                                  selected ? "model-chip-active" : ""
                                }`}
                                onClick={() => handleModelChange(cap, m, false)}
                              >
                                {m}
                              </button>
                            );
                          })}
                        </div>

                        {!cap.queried_live && (
                          <div className="cap-fallback-note">
                            {cap.note || "未能查询到，显示默认值"}
                          </div>
                        )}
                      </div>
                    );
                  })}
                </div>

                <div className="router-config-block">
                  <div className="router-config-head">
                    <span className="router-config-title">路由模型（语义路由）</span>
                    <label className="router-toggle-label">
                      <input
                        type="checkbox"
                        checked={semanticRouterDraft.enabled}
                        onChange={(e) =>
                          setSemanticRouterDraft((prev) => ({
                            ...prev,
                            enabled: e.target.checked,
                          }))
                        }
                      />
                      <span>
                        {semanticRouterDraft.enabled
                          ? "已开启（自动模式下由路由模型判断派发对象）"
                          : "已关闭（仅使用规则匹配）"}
                      </span>
                    </label>
                  </div>

                  <div className="router-config-head" style={{ marginTop: 10 }}>
                    <span className="router-config-title">执行监督（Watchdog）</span>
                    <label className="router-toggle-label">
                      <input
                        type="checkbox"
                        checked={watchdogEnabledDraft}
                        onChange={(e) => setWatchdogEnabledDraft(e.target.checked)}
                      />
                      <span>
                        {watchdogEnabledDraft
                          ? "已开启（每 30 分钟巡检循环，10 分钟静默先判断再延长，360 分钟兜底）"
                          : "已关闭（10 分钟无输出直接超时，360 分钟兜底）"}
                      </span>
                    </label>
                  </div>

                  <div className="router-config-head" style={{ marginTop: 10 }}>
                    <span className="router-config-title">邮件语义理解（DeepSeek）</span>
                    <label className="router-toggle-label">
                      <input
                        type="checkbox"
                        checked={llmParserFallbackDraft}
                        onChange={(e) => setLlmParserFallbackDraft(e.target.checked)}
                      />
                      <span>
                        {llmParserFallbackDraft
                          ? "开启：仅不含会话、项目、模型、自由返回文件路径、任务、步骤、要求等自由字段的纯封闭接手控制单在本地零调用解析，其余交 DeepSeek 理解"
                          : "关闭：纯协议模式，仅按明写协议与匹配当前缺项的单字段定点补正，不解析自由文本或字段内存查说明" }
                      </span>
                    </label>
                  </div>

                  {(() => {
                    const routerCap =
                      capabilities.find(
                        (c) => c.name === semanticRouterDraft.agent
                      );
                    const modelsList = routerCap?.models ?? (semanticRouterDraft.agent==="DeepSeek" ? ["deepseek-flash"] : []);
                    const srModelVal = semanticRouterDraft.model;
                    const srIsCustom =
                      customRouterModel ||
                      (Boolean(srModelVal) &&
                        modelsList.length > 0 &&
                        !modelsList.includes(srModelVal));
                    const srSelectVal = srIsCustom
                      ? CUSTOM_MODEL_SENTINEL
                      : srModelVal;

                    return (
                      <div className="model-agent-row router-model-row">
                        <div className="model-pair-line">
                          <div className="effort-field">
                            <label className="slot-label">路由 Agent</label>
                            <select
                              className="slot-select"
                              value={semanticRouterDraft.agent}
                              onChange={(e) =>
                                handleRouterAgentChange(e.target.value)
                              }
                            >
                              <option value="DeepSeek">DeepSeek（仅路由）</option>
                              <option value="Gemini">Gemini</option>
                              <option value="GPT">GPT</option>
                            </select>
                          </div>
                          <div className="model-field">
                            <label className="slot-label">
                              路由模型（共 {modelsList.length} 个可用）
                            </label>
                            <select
                              className="slot-select"
                              value={srSelectVal}
                              onChange={(e) =>
                                handleRouterModelSelectChange(e.target.value)
                              }
                            >
                              {modelsList.map((m) => (
                                <option key={m} value={m}>
                                  {m}
                                </option>
                              ))}
                              <option value={CUSTOM_MODEL_SENTINEL}>
                                手动输入其他模型...
                              </option>
                            </select>
                            {srIsCustom && (
                              <input
                                type="text"
                                className="slot-input custom-model-input"
                                value={srModelVal}
                                onChange={(e) => {
                                  setCustomRouterModel(true);
                                  setSemanticRouterDraft((prev) => ({
                                    ...prev,
                                    model: e.target.value,
                                  }));
                                }}
                                placeholder="输入自定义路由模型名"
                              />
                            )}
                          </div>
                        </div>

                        {modelsList.length > 0 && (
                          <div className="available-models-chips router-chips">
                            {modelsList.map((m) => {
                              const selected = !srIsCustom && srModelVal === m;
                              return (
                                <button
                                  key={m}
                                  type="button"
                                  className={`model-chip ${
                                    selected ? "model-chip-active" : ""
                                  }`}
                                  onClick={() => {
                                    setCustomRouterModel(false);
                                    setSemanticRouterDraft((prev) => ({
                                      ...prev,
                                      model: m,
                                    }));
                                  }}
                                >
                                  {m}
                                </button>
                              );
                            })}
                          </div>
                        )}
                      </div>
                    );
                  })()}
                </div>

                <div className="model-actions">
                  <button
                    type="submit"
                    className="ag-btn-primary"
                    disabled={capabilities.length === 0}
                  >
                    保存模型配置
                  </button>
                  {modelSaveMsg && (
                    <span className="save-msg">{modelSaveMsg}</span>
                  )}
                  {modelSaveError && (
                    <span className="model-error">{modelSaveError}</span>
                  )}
                </div>
                {modelWarnings.length > 0 && (
                  <div className="model-warnings">
                    {modelWarnings.map((w, idx) => (
                      <div key={idx}>⚠ {w}</div>
                    ))}
                  </div>
                )}
              </form>
            </div>
          </div>
        ) : (
          <>
            {/* Conversation Stream */}
            <main className="ag-stream" onScroll={phone ? e => {
              const {scrollHeight, scrollTop, clientHeight} = e.currentTarget;
              setReadingHistory(scrollHeight - scrollTop - clientHeight > 64);
            } : undefined} onClick={() => {
              if (historyId && alerts.unread.length) alerts.readSession(historyId);
            }}>
              <div className="ag-stream-inner">
                {phone && (isDraftNew || !phone.ready) ? (
                  <div className="phone-welcome">
                    <h1>今天想做点什么？</h1>
                    {phone.notice && <p role="status">{phone.notice}</p>}
                    {!phone.ready && <button onClick={()=>phone.open(phone.canDispatch?"dispatch":"connection")}>
                      {phone.canDispatch ? "新建派发" : "连接桌面端"}</button>}
                  </div>
                ) : isDraftNew ? (
                  <div className="ag-welcome">
                    <div className="ag-welcome-mark">H</div>
                    <h2>开始一段新对话</h2>
                    {draftProjectId && projectById[draftProjectId] && (
                      <div className="ag-welcome-project">
                        📁 归属项目：{projectById[draftProjectId].name}（
                        {projectById[draftProjectId].path}）
                      </div>
                    )}
                    <p>
                      当前会话内所有准入 Agent 共享完整对话上下文，与其他会话完全隔离。
                    </p>
                    <p className="ag-welcome-sub">
                      在上方可设置标题、所属项目与准入成员；发送第一条消息后会话才会被创建。支持拖拽或 Ctrl+V 粘贴图片与文件。
                    </p>
                  </div>
                ) : (
                  <>
                    {history?.id === historyId && history?.error ? (
                      <p role="alert" className="ag-welcome-sub">{history.error}</p>
                    ) : messages.length === 0 && activeLiveRuns.length === 0 && activePausedTasks.length === 0 && (
                      <div className="ag-welcome">
                        <p className="ag-welcome-sub">
                          {historyId && history?.id !== historyId ? "正在加载会话…" : "暂无消息，在下方输入内容或添加附件开始对话。"}
                        </p>
                      </div>
                    )}
                    {historyRows}

                    {/* Live Antigravity-style Step Logs for Active Runs (disappear automatically on completion) */}
                    {activeLiveRuns.map((run) => {
                      if (!Object.prototype.hasOwnProperty.call(MEMBER_META,run.agent)) return null;
                      const meta = MEMBER_META[run.agent];
                      const events = run.events?.filter(knownProcessEvent) ?? [];
                      const pending = run.pending_approval;
                      return (
                        <div key={run.run_id} className="ag-live-run-wrap">
                          <div
                            className="ag-avatar"
                            style={{
                              color: meta.color,
                              backgroundColor: meta.tint,
                              borderColor: `${meta.color}33`,
                            }}
                          >
                            {meta.badge}
                          </div>
                          <div className="ag-live-card">
                            <div className="ag-live-head">
                              <div className="ag-live-head-left">
                                <span
                                  className="ag-status-badge"
                                  style={{
                                    color: meta.color,
                                    backgroundColor: meta.tint,
                                  }}
                                >
                                  {meta.name}
                                </span>
                                <span className="ag-running-dot" />
                                <span className="ag-live-status-text">
                                  {pending
                                    ? "等待你的批准"
                                    : events.length > 0
                                      ? "执行中"
                                      : "思考中"}
                                </span>
                                <span className="ag-live-elapsed">
                                  已用 {run.elapsed_secs} 秒
                                </span>
                              </div>
                              <span className="ag-live-label" title={run.label}>
                                {run.label}
                              </span>
                            </div>

                            <div className="ag-step-list">
                              {events.length === 0 ? (
                                <div className="ag-step-placeholder">
                                  正在分析任务并准备执行…
                                </div>
                              ) : (
                                events.map((ev) =>
                                  renderProcessEventRow(ev, run.run_id, false)
                                )
                              )}
                            </div>

                            {/* Interactive Approval Prompt inside Chat */}
                            {pending && (
                              <div className="ag-approval-box" data-alert-request={pending.request_id}>
                                <div className="ag-approval-head">
                                  <span className="ag-approval-pill">权限申请</span>
                                  <span className="ag-approval-summary">
                                    {pending.summary}
                                  </span>
                                </div>
                                {pending.detail &&
                                  pending.detail.trim() &&
                                  pending.detail.trim() !== pending.summary.trim() && (
                                    <pre className="ag-approval-detail">
                                      {pending.detail}
                                    </pre>
                                  )}
                                {(!phone || phone.tasks && phone.canAct("approval")) && <div className="ag-approval-actions">
                                  <button
                                    type="button"
                                    className="ag-btn-approve"
                                    disabled={
                                      submittingApprovalId === pending.request_id
                                    }
                                    onClick={() =>
                                      void handleRespondApproval(
                                        pending.request_id,
                                        true
                                      )
                                    }
                                  >
                                    批准
                                  </button>
                                  <button
                                    type="button"
                                    className="ag-btn-deny"
                                    disabled={
                                      submittingApprovalId === pending.request_id
                                    }
                                    onClick={() =>
                                      void handleRespondApproval(
                                        pending.request_id,
                                        false
                                      )
                                    }
                                  >
                                    拒绝
                                  </button>
                                </div>}
                              </div>
                            )}
                          </div>
                        </div>
                      );
                    })}
                    {/* Paused Tasks awaiting Takeover */}
                    {activePausedTasks.map((task) => {
                      const paused = task.paused_state;
                      if (!paused) return null;
                      const wait = paused.quota_wait;
                      const failedStep = paused.task.steps[paused.failed_step_pos];
                      const remainingSteps = remainingPausedSteps(paused);
                      return (
                        <div key={task.task_id} data-alert-paused={task.task_id} className="ag-paused-card">
                          <div className="ag-paused-head">
                            <div className="ag-paused-head-left">
                              <span className="ag-paused-pill">{quotaWaitLabel(wait)}</span>
                              <span className="ag-paused-title">
                                任务 {task.task_id} · 步骤{" "}
                                {failedStep?.index ?? paused.failed_step_pos + 1}（
                                {agentDisplayName(paused.failed_agent)}）{wait ? "额度耗尽" : "执行失败"}
                              </span>
                            </div>
                            {wait && (!phone || phone.tasks && phone.canAct("pause")) && (
                              <div className="ag-quota-actions">
                                <button type="button" onClick={() => stopQuotaRecovery(task, false)}>暂停自动恢复</button>
                                <button type="button" onClick={() => stopQuotaRecovery(task, true)}>取消任务</button>
                              </div>
                            )}
                            {canTakeover && effectiveAllowedAgents.length>0 && <button
                              type="button"
                              className="ag-takeover-btn"
                              onClick={() => handleOpenTakeoverModal(task)}
                            >
                              接手
                            </button>}
                          </div>
                          <div className="ag-paused-reason">
                            {wait ? quotaWaitDetail(wait) : "失败原因：" + paused.failure_reason}
                          </div>
                          <div className="ag-paused-steps">
                            <div className="ag-paused-steps-label">剩余步骤：</div>
                            {remainingSteps.map((st, idx) => {
                              const isFirst = idx === 0;
                              const isRev = paused.review_step_indices.includes(
                                st.index
                              );
                              const modelText = st.model?.trim() || "默认";
                              const effText =
                                st.effective_effort?.trim() ||
                                st.effort.toLowerCase();
                              return (
                                <div
                                  key={`${task.task_id}-rem-${st.index}`}
                                  className="ag-paused-step-row"
                                >
                                  <span className="ag-paused-step-tag">
                                    步骤 {st.index} ·{" "}
                                    {wait && (isFirst || paused.task.mode === "Parallel")
                                      ? "待自动恢复"
                                      : isFirst
                                      ? "待接手"
                                      : isRev
                                        ? "独立审查"
                                        : "后续步骤"}
                                  </span>
                                  <span className="ag-paused-step-meta">
                                    {agentDisplayName(st.agent)} / {modelText} /{" "}
                                    {effText}
                                  </span>
                                  <span className="ag-paused-step-inst">
                                    {st.instruction}
                                  </span>
                                </div>
                              );
                            })}
                          </div>
                        </div>
                      );
                    })}
                  </>
                )}
                <div ref={messagesEndRef} />
              </div>
            </main>

            {phone && readingHistory && <div className="phone-jump-anchor">
              <button className="phone-jump" aria-label="回到最新消息"
                onClick={()=>setReadingHistory(false)}><Icon name="down"/></button>
            </div>}

            {/* Floating Antigravity-style Composer */}
            {(!phone || phone.composer) && <footer className="ag-composer-wrap" onMouseDown={phone ? e=>{
              // Don't bring back the tab bar between pointer down and click.
              if ((e.target as Element).closest("button") && document.activeElement?.matches(".ag-textarea")) e.preventDefault();
            } : undefined} onClickCapture={phone ? e=>{
              if ((e.target as Element).closest("button:not(.ag-send-btn)") && document.activeElement instanceof HTMLTextAreaElement)
                document.activeElement.blur();
            } : undefined}>
              {!effectiveAllowedAgents.length && <div role="status">此会话没有可用的执行成员，仅可查看或记录。请新建会话派发任务。</div>}
              {phone && <>
                {phone.ready && phone.canControl && !phone.tasks && <button className="phone-enable" onClick={()=>setOptions(true)}>
                  <Icon name="desktop"/>首次派发需电脑授权，查看步骤 ›</button>}
                {phone.tasks && isActiveSessionRunning && <div className="phone-running">
                  <span>{selectedAgent===null ? "正在执行" : chatUnavailable ? "执行中 · 当前连接不支持追加要求" : "执行中 · 发送新要求将打断当前步骤"}</span>
                  {canInterrupt && <button disabled={interrupting} onClick={()=>setConfirmInterruptModal(true)}>
                    <Icon name="stop"/>{interrupting?"打断中…":"打断"}</button>}
                </div>}
                {recordUnavailable ? <div role="status">当前连接不支持仅记录，请重新选择派发方式。</div> :
                  chatUnavailable && !isActiveSessionRunning && <div role="status">当前连接不支持继续此对话，请新建对话。</div>}
                {sendError && <div className="send-error" role="alert">{sendError}</div>}
              </>}
              <div className="ag-composer-box">
                {pendingFiles.length > 0 && (
                  <div className="ag-pending-strip">
                    {pendingFiles.map((f) => (
                      <div key={f.tempId} className="ag-pending-chip">
                        {f.is_image && f.preview_url ? (
                          <img
                            src={f.preview_url}
                            alt={f.file_name}
                            className="ag-pending-thumb"
                          />
                        ) : (
                          <span className="ag-pending-icon">📄</span>
                        )}
                        <div className="ag-pending-info">
                          <span className="ag-pending-name" title={f.file_name}>
                            {f.file_name}
                          </span>
                          <span className="ag-pending-size">
                            {formatFileSize(f.size_bytes)}
                          </span>
                        </div>
                        <button
                          type="button"
                          className="ag-pending-remove"
                          title="移除附件"
                          onClick={() =>
                            setPendingFiles((prev) =>
                              prev.filter((item) => item.tempId !== f.tempId)
                            )
                          }
                        >
                          ×
                        </button>
                      </div>
                    ))}
                  </div>
                )}

                <textarea
                  className="ag-textarea"
                  rows={phone ? 1 : 2}
                  aria-label={phone ? "派发内容" : undefined}
                  value={inputText}
                  onChange={(e) => setInputText(e.target.value)}
                  onKeyDown={phone ? undefined : handleInputKeyDown}
                  onPaste={handlePaste}
                  placeholder={phone ? (listening ? "正在听…" : selectedAgent === null ? "仅记录消息" :
                    isDraftNew ? "给 Harness 发消息" : isActiveSessionRunning ? "加入新要求" : "继续对话") :
                    selectedAgent === "Auto"
                      ? "输入消息，自动路由给本会话内最合适的准入 Agent（Enter 发送，Shift+Enter 换行，Ctrl+V 粘贴图片）"
                      : selectedAgent
                        ? `输入消息发给 ${agentDisplayName(
                            selectedAgent
                          )}（Enter 发送，Shift+Enter 换行，可拖拽或粘贴文件）`
                        : "输入消息记录，或 @Gemini / @GPT 派发（Enter 发送，Shift+Enter 换行）"
                  }
                />

                <div className="ag-composer-toolbar">
                  <div className="ag-toolbar-left">
                    {(!phone || phone.chatAttachments) && <><input
                      ref={fileInputRef}
                      type="file"
                      multiple
                      style={{ display: "none" }}
                      onChange={handleFileInputChange}
                    />
                    <button
                      type="button"
                      className="ag-attach-btn"
                      aria-label={phone ? "添加图片或文件" : undefined}
                      title="添加图片或文件"
                      onClick={() => fileInputRef.current?.click()}
                    >
                      {phone ? <Icon name="add"/> : "📎 附件"}
                    </button></>}
                    {phone?.tasks && <div className="phone-tools">
                      <button aria-label="派发设置" onClick={()=>setOptions(true)}>
                        <span>{dispatchLabel}</span><Icon name="down"/></button>
                      <button aria-label="选择项目" title={composerProject || "选择项目"}
                        onClick={()=>activeSession?setMoveSessionModal(activeSession):setOptions(true)}>
                        <Icon name="folder"/><span>{composerProject || "项目"}</span>
                      </button>
                    </div>}

                    {!phone && <div className="ag-picker-group">
                      <button
                        type="button"
                        className={`ag-pill-btn ${
                          selectedAgent === null ? "ag-pill-btn-active" : ""
                        }`}
                        onClick={() => setSelectedAgent(null)}
                      >
                        无
                      </button>
                      <button
                        type="button"
                        disabled={!effectiveAllowedAgents.length}
                        className={`ag-pill-btn ${
                          selectedAgent === "Auto" ? "ag-pill-btn-active" : ""
                        }`}
                        onClick={() => setSelectedAgent("Auto")}
                      >
                        自动
                      </button>
                      {effectiveAllowedAgents.map((a) => (
                        <button
                          key={a}
                          type="button"
                          className={`ag-pill-btn ${
                            selectedAgent === a ? "ag-pill-btn-active" : ""
                          }`}
                          onClick={() => setSelectedAgent(a)}
                        >
                          {agentDisplayName(a)}
                        </button>
                      ))}
                    </div>}
                  </div>

                  <div className="ag-toolbar-right">
                    {!phone && (sendError ? (
                      <span className="send-error">{sendError}</span>
                    ) : (
                      isActiveSessionRunning &&
                      selectedAgent !== null && (
                        <span className="ag-busy-queue-hint">
                          发送将打断当前步骤并立即执行
                        </span>
                      )
                    ))}
                    {!phone && isActiveSessionRunning && (
                      <button
                        type="button"
                        className="ag-interrupt-btn"
                        disabled={interrupting}
                        title="立即打断当前正在执行的步骤（不影响排队的邮件任务）"
                        onClick={() => setConfirmInterruptModal(true)}
                      >
                        {interrupting ? "打断中..." : "打断"}
                      </button>
                    )}
                    {phone && <button className="phone-mic" aria-label="语音输入" disabled={listening || sending}
                      onClick={()=>void dictate()}><Icon name="mic"/></button>}
                    <button
                      type="button"
                      className="ag-send-btn"
                      aria-label={phone ? (sending ? "发送中" : "发送") : undefined}
                      disabled={
                        sending || listening || phone?.offline || chatUnavailable ||
                        (!inputText.trim() && pendingFiles.length === 0)
                      }
                      onClick={() => void handleSendMessage()}
                    >
                      {phone ? (sending ? "…" : <Icon name="send"/>) : sending ? "发送中..." : "发送"}
                    </button>
                  </div>
                </div>
              </div>
            </footer>}
            {phone && (phone.canList || phone.canView) && <PhoneNav current="home" canList={phone.canList}
              canDispatch={phone.canDispatch} canView={phone.canView} unread={phone.unread.length}
              onOpen={page=>{ if(page!=="home") phone.open(page); else setReadingHistory(false); }}/>}
          </>
        )}

        {/* Drag-and-drop overlay */}
        {isDragging && !showSettings && (
          <div className="ag-drop-overlay">
            <div className="ag-drop-card">松开鼠标以添加图片或文件附件</div>
          </div>
        )}
      </div>

      {showUpdateDialog && (
        <div className="ag-modal-backdrop">
          <div className="ag-modal" role="dialog" aria-modal="true" aria-labelledby="update-title">
            <div className="ag-modal-title" id="update-title">应用更新</div>
            <p role="status" aria-live="polite">{updateMessage}</p>
            {availableUpdate && <>
              <p>当前版本 {availableUpdate.currentVersion} → {availableUpdate.version}</p>
              {availableUpdate.body && <p style={{ whiteSpace: "pre-wrap" }}>{availableUpdate.body}</p>}
              <p>安装将退出当前程序，请先完成正在运行的任务。</p>
            </>}
            {updateBusy && <progress aria-label="更新进度" max={100} value={updateProgress} />}
            <div className="ag-modal-actions">
              <button type="button" className="ag-btn-secondary" autoFocus disabled={updateBusy} onClick={dismissUpdate}>
                {availableUpdate ? "暂不更新" : "关闭"}
              </button>
              {availableUpdate && <button type="button" className="ag-btn-primary" disabled={updateBusy}
                onClick={() => void installUpdate()}>下载并安装</button>}
            </div>
          </div>
        </div>
      )}

      {/* Add Project Modal */}
      {addProjectModal && (
        <div
          className="ag-modal-backdrop"
          onClick={() => setAddProjectModal(null)}
        >
          <form
            className="ag-modal"
            onClick={(e) => e.stopPropagation()}
            onSubmit={handleConfirmAddProject}
          >
            <div className="ag-modal-title">添加项目</div>
            {phone?<><label className="ag-modal-field">电脑文件夹绝对路径
              <input disabled={browsing} value={addProjectModal.path} onChange={e=>{setFolders(undefined);setAddProjectModal({...addProjectModal,path:e.target.value})}}/>
            </label>
            {!phone.projectBrowser && <small>当前桌面只支持手动填写路径，更新桌面后可浏览目录。</small>}
            {phone.projectBrowser && <div className="phone-folders">
              <button type="button" disabled={browsing} onClick={()=>void browseFolder(addProjectModal.path)}>{browsing?"读取中…":"浏览电脑目录"}</button>
              {folders?.parent!==undefined && <button type="button" disabled={browsing} onClick={()=>void browseFolder(folders.parent!)}>返回上级</button>}
              {folders?.folders.map(path=><button type="button" disabled={browsing} key={path} onClick={()=>void browseFolder(path)}>{folderBaseName(path)||path}</button>)}
              {folders && !folders.folders.length && <small>没有可浏览的子目录</small>}
            </div>}</>:<div className="ag-modal-path" title={addProjectModal.path}>
              📁 {addProjectModal.path}
            </div>}
            <div className="ag-modal-field">
              <label htmlFor="proj-name-input">项目名称</label>
              <input
                id="proj-name-input"
                type="text"
                autoFocus={!phone}
                value={addProjectModal.name}
                onChange={(e) =>
                  setAddProjectModal((prev) =>
                    prev ? { ...prev, name: e.target.value, customName:!!e.target.value.trim() } : null
                  )
                }
                placeholder="默认使用文件夹名"
              />
            </div>
            {projectError && (
              <div className="model-error" style={{ marginBottom: 10 }}>
                {projectError}
              </div>
            )}
            <div className="ag-modal-actions">
              <button
                type="button"
                className="ag-btn-ghost"
                onClick={() => setAddProjectModal(null)}
              >
                取消
              </button>
              <button type="submit" className="ag-btn-primary">
                确认添加
              </button>
            </div>
          </form>
        </div>
      )}

      {/* Rename Project Modal */}
      {renameProjectModal && (
        <div
          className="ag-modal-backdrop"
          onClick={() => setRenameProjectModal(null)}
        >
          <form
            className="ag-modal"
            onClick={(e) => e.stopPropagation()}
            onSubmit={handleConfirmRenameProject}
          >
            <div className="ag-modal-title">重命名项目</div>
            <div className="ag-modal-path">{renameProjectModal.project.path}</div>
            <div className="ag-modal-field">
              <label htmlFor="proj-rename-input">新名称</label>
              <input
                id="proj-rename-input"
                type="text"
                autoFocus
                value={renameProjectModal.name}
                onChange={(e) =>
                  setRenameProjectModal((prev) =>
                    prev ? { ...prev, name: e.target.value } : null
                  )
                }
              />
            </div>
            <div className="ag-modal-actions">
              <button
                type="button"
                className="ag-btn-ghost"
                onClick={() => setRenameProjectModal(null)}
              >
                取消
              </button>
              <button
                type="submit"
                className="ag-btn-primary"
                disabled={!renameProjectModal.name.trim()}
              >
                保存
              </button>
            </div>
          </form>
        </div>
      )}

      {/* Delete Project Confirmation Modal (safe: never deletes disk files) */}
      {confirmDeleteProject && (
        <div
          className="ag-modal-backdrop"
          onClick={() => setConfirmDeleteProject(null)}
        >
          <div className="ag-modal" onClick={(e) => e.stopPropagation()}>
            <div className="ag-modal-title">移除项目</div>
            <p className="ag-modal-desc">
              确认从项目列表中移除「{confirmDeleteProject.name}」吗？
              <br />
              <strong>不会删除</strong>磁盘上的文件夹（{confirmDeleteProject.path}
              ）和任何文件；该项目下的会话将保留，归属清空并回到下方会话列表。
            </p>
            <div className="ag-modal-actions">
              <button
                type="button"
                className="ag-btn-ghost"
                onClick={() => setConfirmDeleteProject(null)}
              >
                取消
              </button>
              <button
                type="button"
                className="ag-btn-danger"
                onClick={() => void handleConfirmDeleteProject()}
              >
                仅从列表移除
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Move Session to Project Modal */}
      {moveSessionModal && (
        <div
          className="ag-modal-backdrop"
          onClick={() => setMoveSessionModal(null)}
        >
          <div className="ag-modal" onClick={(e) => e.stopPropagation()}>
            <div className="ag-modal-title">修改会话归属项目</div>
            <p className="ag-modal-desc" style={{ marginBottom: 12 }}>
              为会话「{moveSessionModal.title}」选择归属项目。归属项目后，该会话的 Agent 调用将自动在项目目录中工作。
            </p>
            <div className="ag-move-list">
              <button
                type="button"
                className={`ag-move-item ${
                  !moveSessionModal.project_id ? "ag-move-item-active" : ""
                }`}
                onClick={() =>
                  void handleSetSessionProject(moveSessionModal.id, null)
                }
              >
                <span>移出项目（回到会话列表）</span>
                {!moveSessionModal.project_id && <span>✓</span>}
              </button>
              {projects.map((p) => {
                const active = moveSessionModal.project_id === p.id;
                return (
                  <button
                    key={p.id}
                    type="button"
                    className={`ag-move-item ${
                      active ? "ag-move-item-active" : ""
                    }`}
                    onClick={() =>
                      void handleSetSessionProject(moveSessionModal.id, p.id)
                    }
                  >
                    <span className="ag-move-item-main">
                      <span>📁 {p.name}</span>
                      <span className="ag-move-item-path">{p.path}</span>
                    </span>
                    {active && <span>✓</span>}
                  </button>
                );
              })}
            </div>
            <div className="ag-modal-actions" style={{ marginTop: 14 }}>
              <button
                type="button"
                className="ag-btn-ghost"
                onClick={() => setMoveSessionModal(null)}
              >
                关闭
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Interrupt Current Step Confirmation Modal */}
      {confirmInterruptModal && (
        <div
          className="ag-modal-backdrop"
          onClick={() => !interrupting && setConfirmInterruptModal(false)}
        >
          <div className="ag-modal" onClick={(e) => e.stopPropagation()}>
            <div className="ag-modal-title">打断当前步骤</div>
            <p className="ag-modal-desc">
              确定打断当前步骤吗？未完成的工作会丢失，已写到磁盘的文件保留
            </p>
            <div className="ag-modal-actions">
              <button
                type="button"
                className="ag-btn-ghost"
                disabled={interrupting}
                onClick={() => setConfirmInterruptModal(false)}
              >
                取消
              </button>
              <button
                type="button"
                className="ag-btn-danger"
                disabled={interrupting}
                onClick={() => void handleConfirmInterrupt()}
              >
                {interrupting ? "正在打断..." : "确认打断"}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Takeover Paused Task Modal */}
      {takeoverModal && (
        <div
          className="ag-modal-backdrop"
          onClick={() => !submittingTakeover && closeTakeoverModal()}
        >
          <form
            className="ag-modal"
            onClick={(e) => e.stopPropagation()}
            onSubmit={handleConfirmTakeover}
          >
            <div className="ag-modal-title">
              接手任务 {takeoverModal.task.task_id}
            </div>
            {sendError && <p className="ag-takeover-alert" role="alert">{sendError}</p>}
            <p className="ag-modal-desc" style={{ marginBottom: 12 }}>
              选择接手步骤{" "}
              {takeoverModal.paused.task.steps[
                takeoverModal.paused.failed_step_pos
              ]?.index ?? takeoverModal.paused.failed_step_pos + 1}{" "}
              {phone ? "的执行者，接着当前会话继续。" : "的 Agent（将在当前会话上下文中继续完成，随后按原 DISPATCH 顺序独立执行剩余步骤并发送 DONE）。"}
            </p>
            <div className="ag-modal-field">
              <label>选择接手 Agent</label>
              <div className="ag-takeover-agents">
                {effectiveAllowedAgents.map((a) => {
                  const selected = takeoverModal.agent === a;
                  const meta = MEMBER_META[a];
                  return (
                    <button
                      key={a}
                      type="button"
                      className={`ag-agent-toggle ${
                        selected ? "ag-agent-toggle-on" : ""
                      }`}
                      style={
                        selected
                          ? {
                              borderColor: meta.color,
                              color: meta.color,
                              backgroundColor: meta.tint,
                            }
                          : undefined
                      }
                      onClick={() => changeTakeoverConfig(a)}
                    >
                      {selected ? "✓ " : ""}
                      {agentDisplayName(a)}
                    </button>
                  );
                })}
              </div>
            </div>
            <div className="ag-modal-field">
              <div className="ag-modal-field-head">
                <label htmlFor="takeover-model-input">模型</label>
                <button
                  type="button"
                  className="ag-takeover-refresh-btn"
                  disabled={takeoverModelQuery.status === "loading"}
                  onClick={() => void refreshTakeoverModels()}
                >
                  {takeoverModelQuery.status === "loading" ? "查询中…" : "刷新模型"}
                </button>
              </div>
              {takeoverNotice && (
                <p
                  className={
                    takeoverNotice.kind === "error"
                      ? "ag-takeover-alert"
                      : "ag-takeover-status"
                  }
                  role={takeoverNotice.kind === "error" ? "alert" : "status"}
                >
                  {takeoverNotice.text}
                </p>
              )}
              {takeoverOtherNotice && (
                <p className="ag-takeover-status" role="status">
                  {takeoverOtherNotice}
                </p>
              )}
              <select
                id="takeover-model-input"
                value={takeoverModal.model}
                onChange={(e) => changeTakeoverConfig(takeoverModal.agent, e.target.value)}
              >
                <option value="">
                  沿用原步骤或默认模型
                  {originalModel || takeoverDefaultModel
                    ? `（${originalModel || takeoverDefaultModel}）`
                    : ""}
                </option>
                {originalModel && !takeoverModels.includes(originalModel) && (
                  <option value={originalModel}>{originalModel}（原步骤配置）</option>
                )}
                {takeoverModal.model &&
                  takeoverModal.model !== originalModel &&
                  !takeoverModels.includes(takeoverModal.model) && (
                    <option value={takeoverModal.model}>{takeoverModal.model}</option>
                  )}
                {takeoverModels.map((model) => (
                  <option key={model} value={model}>
                    {model}
                  </option>
                ))}
                {takeoverModelQuery.status !== "loading" && takeoverModels.length === 0 && (
                  <option value="__takeover_empty__" disabled>
                    暂未查到实时可用模型，请点击刷新
                  </option>
                )}
              </select>
            </div>
            <div className="ag-modal-field">
              <label htmlFor="takeover-effort-input">推理强度（可选）</label>
              <select
                id="takeover-effort-input"
                value={takeoverModal.effort}
                onChange={(e) =>
                  setTakeoverModal((prev) =>
                    prev ? { ...prev, effort: e.target.value } : null
                  )
                }
              >
                <option value="">沿用原步骤或默认强度</option>
                {takeoverModal.effort && !takeoverEfforts.includes(takeoverModal.effort) && (
                  <option value={takeoverModal.effort}>
                    {formatEffortLabel(agentDisplayName(takeoverModal.agent), takeoverModal.effort)}
                    （原配置）
                  </option>
                )}
                {takeoverEfforts.map((effort) => (
                  <option key={effort} value={effort}>
                    {formatEffortLabel(agentDisplayName(takeoverModal.agent), effort)}
                  </option>
                ))}
              </select>
              {takeoverModelQuery.status !== "loading" &&
                takeoverModels.length > 0 &&
                effectiveTakeoverModel &&
                takeoverEfforts.length === 0 && (
                  <p className="ag-takeover-status" role="status">
                    未查到模型 {effectiveTakeoverModel} 的可用推理强度，请在上方选择实时模型或刷新。
                  </p>
                )}
            </div>
            {phone && <div className="ag-modal-field">
              <label htmlFor="takeover-extra">补充要求（可选）</label>
              <textarea id="takeover-extra" rows={3} value={takeoverModal.extra}
                onChange={e=>setTakeoverModal({...takeoverModal, extra:e.target.value})}/>
            </div>}
            <div className="ag-modal-actions" style={{ marginTop: 14 }}>
              <button
                type="button"
                className="ag-btn-ghost"
                disabled={submittingTakeover}
                onClick={closeTakeoverModal}
              >
                取消
              </button>
              <button
                type="submit"
                className="ag-btn-primary"
                disabled={submittingTakeover}
              >
                {submittingTakeover ? "提交中..." : "确认接手"}
              </button>
            </div>
          </form>
        </div>
      )}

      {/* Delete Session Confirmation Modal */}
      {confirmDeleteSession && (
        <div
          className="ag-modal-backdrop"
          onClick={() => setConfirmDeleteSession(null)}
        >
          <div className="ag-modal" onClick={(e) => e.stopPropagation()}>
            <div className="ag-modal-title">删除会话</div>
            <p className="ag-modal-desc">
              确认删除「{confirmDeleteSession.title}」吗？该会话的历史消息与本地附件将被移除，不可恢复。
            </p>
            <div className="ag-modal-actions">
              <button
                type="button"
                className="ag-btn-ghost"
                onClick={() => setConfirmDeleteSession(null)}
              >
                取消
              </button>
              <button
                type="button"
                className="ag-btn-danger"
                onClick={() => void handleConfirmDelete()}
              >
                确认删除
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Image Lightbox Modal */}
      {canOpenFiles && lightboxAtt && (
        <div
          className="ag-lightbox-backdrop"
          onClick={() => setLightboxAtt(null)}
        >
          <div className="ag-lightbox-box" onClick={(e) => e.stopPropagation()}>
            <div className="ag-lightbox-head">
              <span className="ag-lightbox-name">{lightboxAtt.fileName}</span>
              <div className="ag-lightbox-actions">
                <button
                  type="button"
                  className="ag-btn-ghost"
                  onClick={() => void handleOpenFile(lightboxAtt.filePath)}
                >
                  用默认程序打开
                </button>
                <button
                  type="button"
                  className="ag-btn-ghost"
                  onClick={() => setLightboxAtt(null)}
                >
                  关闭
                </button>
              </div>
            </div>
            <img
              src={lightboxAtt.url}
              alt={lightboxAtt.fileName}
              className="ag-lightbox-img"
            />
          </div>
        </div>
      )}
    </div>
  );
}
