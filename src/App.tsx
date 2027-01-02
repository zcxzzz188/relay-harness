import { loopActions, applyProgress, contextView, modelLabel, replyModel, displayTitle, matchesSession, messageText, systemText, type LiveProgress } from "./progress";
import { ProcessTimeline, knownProcessEvent } from "./ProcessTimeline";
import { ModelPicker } from "./ui/ModelPicker";
import { ContextMeter } from "./ui/ContextMeter";
import {
  buildEditableSelections,
  changedModelSelections,
  saveModelDraft,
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
import { TurnStream, TurnDetails } from './TurnStream';
import { AlertDialog, Collapsible, Dialog, Popover, Select, Sheet, Switch } from "./ui/primitives";
import { Check, ChevronRight, FileText, Pencil, Trash2 } from "lucide-react";
import { MarkdownView, normalizeLocalPathKey } from "./MarkdownView";
import { CodexAccountsSettings } from "./CodexAccountsSettings";
import { MobileAccessSettings, SettingsSelect } from "./MobileAccessSettings";
import { useTaskAlerts } from "./useTaskAlerts";
import { complete, identity, jumpReady, shareSnapshot, matchesAlert, resolveAlertClick, revealAlert, sameTarget, seekVisible, waitForJumpSync, titles as alertTitles,
  type ActiveJump, type AlertLookup, type JumpResult, type TaskAlert } from "./taskAlerts";
import { Icon, PhoneBar, PhoneLinks, PhoneNav, isLayerEscape, useDrawerSwipe, usePhoneBack, type Phone } from "./mobile/ChatChrome";
import { CustomSteps, GrantHelp, MessageModels, RolePicker, phoneAgents, type ChatMode, type Overrides } from "./mobile/ChatOptions";
import { Control, runBatchAction, type CanLeave } from "./mobile/Control";
import { runSerialized } from "./mobile/workspace";
import {
  batchAction,
  batchReport,
  chatRequest,
  interruptRequest,
  receiptRequest,
  editSentMask,
  resolveDispatchedTarget,
  resolveDispatchSession,
  resolveRemountScroll,
  selectSessionBatch,
  shouldReloadHistory,
  WorkspacePaused,
  type InterruptRequest,
  type SavedScrollState,
  type SessionBatchItem,
} from "./mobile/protocol";
import type {
  AgentCapability,
  AgentKind,
  AgentModelSelection,
  RoleChoices,
  StepChoice,
  AppConfig,
  AppSnapshot,
  Attachment,
  AttachmentUpload,
  ChatMessage,
  ChatSender,
  DispatchTarget,
  LiveStepRun,
  LoopAction,
  ModelSettingsPayload,
  PausedTaskState,
  PermissionMode,
  Project,
  SaveModelResult,
  SemanticRouterConfig,
  SendMessageResult,
  Session,
  TaskRecord,
} from "./types";

const memberNames: Record<ChatSender, string> = {
  Muse: "Muse", Gemini: "Gemini", Gpt: "GPT", DeepSeek: "DeepSeek", Me: "我",
};

function Avatar({sender}: {sender:ChatSender}) {
  return <span className={"ag-avatar ag-avatar-"+sender} role="img" aria-label={memberNames[sender]}>
    {sender === "Gemini" ? "Ge" : sender === "Gpt" ? "GPT" : memberNames[sender][0]}
  </span>;
}

function MemberDot({sender}: {sender: ChatSender}) {
  return <span className={"ag-member-dot ag-member-" + sender} aria-hidden />;
}

type ComposerMode = ChatMode | DispatchTarget | "" | "unavailable";
type PickerItem<T> = {value: T; label: string; disabled?: boolean};
type ChatPanel = "options" | "project" | "mode" | "history" | "context" | `project-${string}`;
type ChatPicker = "logs" | "rounds";

function ComposerPicker<T extends string>({mobile, label, value, items, icon, onChange, ...props}: {
  mobile: boolean; label: string; value: T; items: PickerItem<T>[]; icon?: React.ReactNode;
  open: boolean; onOpenChange: (open: boolean) => void; disabled?: boolean; onChange: (value: T) => void;
}) {
  if (!mobile) return <Select<T> label={label} items={items} value={value} {...props}
    onValueChange={next => { if (next !== null) onChange(next); }} />;
  const current = items.find(item => item.value === value)?.label ?? label;
  return <Sheet {...props} title={label} triggerLabel={label + "，" + current}
    trigger={<>{icon}<span>{current}</span>{!icon && <Icon name="down" size={14} />}</>}>
    <div className="ag-choice-list">
      {items.map(item => (
        <button key={item.value} disabled={item.disabled} type="button" aria-pressed={item.value === value}
          onClick={() => { onChange(item.value); props.onOpenChange(false); }}>
          {item.label}{item.value === value && <Check size={16} aria-hidden />}
        </button>
      ))}
    </div>
  </Sheet>;
}

const NO_MESSAGES: ChatMessage[] = [];
const legacyHint = "这台电脑不支持自定义、循环或协作。正文、附件和步骤都已保留。改用旧版派发后，请重新安排步骤。";
const keptDraftHint = "原草稿已保留。连接支持此方式的电脑后可以继续编辑。";
const ALL_AGENTS: AgentKind[] = ["Gemini", "Gpt"];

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

function takeoverDefault(paused: PausedTaskState, agent: AgentKind, selections: Record<string, AgentModelSelection>) {
  const saved = selections[agentDisplayName(agent)];
  const role = paused.task.steps[paused.failed_step_pos]?.role;
  return (role && saved?.role_defaults?.[role]?.model) || saved?.model?.trim() || "";
}

function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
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

function ProjectSessions({ sessions, renderItem }: {
  sessions: Session[];
  renderItem: (session: Session) => React.ReactNode;
}) {
  const [visibleCount, setVisibleCount] = useState(5);
  const hasMore = visibleCount < sessions.length;

  return (
    <div className="ag-project-sessions">
      {sessions.length === 0 ? (
        <div className="ag-project-sessions-empty">暂无会话</div>
      ) : sessions.slice(0, visibleCount).map((session) => renderItem(session))}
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
  const [editingSteps,setEditingSteps]=useState(false);
  const stepControlCanLeave=useRef<CanLeave>(null);
  const [sessionMenu,setSessionMenu]=useState<Session | null>(null);
  const [search, setSearch] = useState("");
  const [readingHistory, setReadingHistory] = useState(false);
  const [panel, setPanel] = useState<ChatPanel | null>(null);
  const [picker, setPicker] = useState<ChatPicker | null>(null);
  const [takeoverFeedback, setTakeoverFeedback] = useState("");
  const [leaveChat, setLeaveChat] = useState<(() => void) | null>(null);
  const options = panel === "options";
  const ChatDialog = phone ? Sheet : Dialog;
  const panelProps = (name: ChatPanel) => ({
    open: panel === name && !phone?.paused,
    onOpenChange: (open: boolean) => setPanel(prev => open ? name : prev === name ? null : prev),
  });
  const pickerProps = (name: ChatPicker) => ({
    open: picker === name && !phone?.paused,
    onOpenChange: (open: boolean) => setPicker(prev => open ? name : prev === name ? null : prev),
  });
  function closeChatMenus() {
    setPanel(null);
    setPicker(null);
  }
  const edited = useRef(new Map<keyof AppConfig, symbol>());
  const markEdited = (field:keyof AppConfig) => edited.current.set(field, Symbol());
  const modelEdited = useRef<symbol | null>(null);
  const [mobileAlerts,setMobileAlerts] = useState<TaskAlert[]>([]);
  type WorkspaceSnapshot = AppSnapshot & {alerts?:TaskAlert[]; alert_lookup?:boolean; history?:{id:string;messages:ChatMessage[]}};
  const [snapshot, setSnapshot] = useState<WorkspaceSnapshot | null>(null);
  const phoneSnapshot = useMemo(()=>shareSnapshot(args=>
    invoke<WorkspaceSnapshot>("get_snapshot",args)),[invoke]);
  const [liveRuns, setLiveRuns] = useState<LiveStepRun[]>([]);
  const [selectedBranches, setSelectedBranches] = useState<Record<string,number>>({});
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
  const isDraftNew = activeSessionId === null;
  const [draftAllowed, setDraftAllowed] = useState<AgentKind[]>(phone ? phoneAgents : ALL_AGENTS);
  const [draftOrigin, setDraftOrigin] = useState<string | null>(null);
  const [draftProjectId, setDraftProjectId] = useState<string | null>(null);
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
  const [semanticRouterDraft, setSemanticRouterDraft] =
    useState<SemanticRouterConfig>({
      enabled: true,
      agent: "DeepSeek",
      model: "deepseek-flash",
    });
  const [watchdogEnabledDraft, setWatchdogEnabledDraft] = useState(true);
  const [llmParserFallbackDraft, setLlmParserFallbackDraft] = useState(false);
  const [rolesFilePath, setRolesFilePath] = useState("");
  const [loadingCaps, setLoadingCaps] = useState(false);
  const [modelSaveMsg, setModelSaveMsg] = useState<string | null>(null);
  const markModelEdited = () => {
    modelEdited.current = Symbol();
    setModelSaveMsg(null);
  };
  const [modelSaveError, setModelSaveError] = useState<string | null>(null);
  const [modelWarnings, setModelWarnings] = useState<string[]>([]);

  // Composer & attachments
  // A notification can open another chat before a file read or send finishes.
  const composerRevision = useRef(0);
  type Draft = { text: string; sent?: boolean[]; files: PendingAttachment[]; steps?: StepChoice[] };
  const [drafts, setDrafts] = useState(() => new Map<string, Draft>());
  // The composer project can change without switching the draft opened from the drawer.
  const draftKey = isDraftNew ? "new:" + (draftOrigin ?? "") : "session:" + activeSessionId;
  // File reads started before the first receipt follow the new session, even
  // when the file finishes loading after the input has switched to it.
  const draftTarget = useMemo(() => ({key: draftKey}), [draftKey]);
  const draft = drafts.get(draftKey);
  const {text: inputText, files: pendingFiles} = draft ?? {text:"", files:[]};
  function editDraft(edit: (draft: Draft) => Draft, destination?: string) {
    const source = draftTarget.key;
    const target = destination ?? source;
    draftTarget.key = target;
    setDrafts(prev => {
      const next = new Map(prev);
      const value = edit(prev.get(source) ?? {text:"", files:[]});
      next.delete(source);
      if (value.text || value.files.length || value.steps) next.set(target, value);
      return next;
    });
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
  const [maxRounds,setMaxRounds]=useState(3);
  const [overrides, setOverrides] = useState<Overrides>({});
  const [roles,setRoles] = useState<Partial<RoleChoices>>({});
  const [listening, setListening] = useState(false);
  const [isDragging, setIsDragging] = useState(false);
  const [sending, setSending] = useState(false);
  const [sendError, setSendError] = useState<string | null>(null);
  const [stopRequest, setStopRequest] = useState<InterruptRequest>();
  const confirmInterruptModal = !!stopRequest;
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
      takeoverDefault(takeoverModal.paused, takeoverModal.agent, loadedSelections) ||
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
  const streamRef = useRef<HTMLElement | null>(null);
  const scrollPositionsRef = useRef(new Map<string, SavedScrollState>());
  const streamMountGenRef = useRef(0);
  const lastRestoredKeyRef = useRef("");
  const wasStreamVisibleRef = useRef(false);
  const dragDepthRef = useRef(0);
  const activeHistoryIdRef = useRef<string | undefined>(undefined);
  type Jump = TaskAlert & {seq:number; verifiedHistory?:ChatMessage[]; lookedUp?:boolean};
  const [jump, setJump] = useState<Jump | null>(null);
  const [waitingJump, setWaitingJump] = useState<number>();
  const [historyRetry, setHistoryRetry] = useState(0);
  const [dispatchRetry, setDispatchRetry] = useState(0);
  const snapshotRef = useRef<AppSnapshot | null>(null);
  snapshotRef.current = snapshot;
  const [sessionBatches, setSessionBatches] = useState<{
    sessionId: string;
    items: SessionBatchItem[];
    loading: boolean;
    error?: string;
  }>({ sessionId: "", items: [], loading: false });
  const [batchRefresh, setBatchRefresh] = useState(0);
  const [missingAlert, setMissingAlert] = useState("");
  const [logBatch, setLogBatch] = useState<string | null>(null);
  const [batchLogs, setBatchLogs] = useState<Record<string, { lines: string[]; loading: boolean }>>({});

  // Reapply desktop events that arrive while an initial or manual snapshot is in flight.
  const snapshotEvents = useRef<(() => void)[] | null>(null);
  async function readSnapshot(current:()=>boolean = ()=>true) {
    const pending: (() => void)[] = [];
    snapshotEvents.current = pending;
    try {
      const next = await (phone ? phoneSnapshot() : invoke<WorkspaceSnapshot>("get_snapshot"));
      if (snapshotEvents.current !== pending || !current()) return;
      setSnapshot(next);
      setLiveRuns(next.live_runs);
      syncSettings(next);
      setWaitingJump(undefined);
      phone?.onHealthy?.();
      return next;
    } finally {
      if (snapshotEvents.current === pending) {
        snapshotEvents.current = null;
        pending.forEach(update => update());
      }
    }
  }

  useEffect(() => {
    if (phone && !phone.ready) return;
    let disposed = false;
    const stops: (() => void)[] = [];
    const track = (stop: () => void) => {
      if (disposed) stop();
      else stops.push(stop);
    };
    // Register before reading the initial state.
    snapshotEvents.current = [];
    const deliver = (update: () => void) => {
      if (disposed) return;
      if (snapshotEvents.current) snapshotEvents.current.push(update);
      else update();
    };
    Promise.allSettled(phone ? [] : [
      listen<AppSnapshot>("harness:state-changed", ({ payload }) => deliver(() => {
        setSnapshot(payload);
        syncSettings(payload);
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
        await readSnapshot();
      })
      .catch(err => {
        if (disposed) return;
        if (phone && (err instanceof WorkspacePaused || document.hidden)) return;
        if (phone && jumpRef.current && deferJump(jumpRef.current.seq, err)) return;
        if (!phone) console.error("get_snapshot failed:", err);
        else if (err?.connectionLoss) phone.onSyncLoss?.();
      });

    return () => {
      disposed = true;
      snapshotEvents.current = null;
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

  const fastPoll = !showSettings && liveRuns.some(run => run.session_id === activeSessionId);
  useEffect(()=>{
    if(!phone?.ready || phone.paused) return;
    let ended=false, timer=0, generation=0;
    if(showSettings && phone.accounts) void loadModelSettings(true);
    async function sync(){
      const ticket=++generation;
      if(!document.hidden) {
        try {
          const id = activeHistoryIdRef.current;
          const previous = historyRef.current;
          const known = previous?.id === id && !previous?.error ? previous : null;
          const next=await phoneSnapshot(
            id ? {sessionId:id, count:known?.count, edits:known?.edits, loopRevision:known?.loopRevision} : {});
          if(!ended && ticket===generation && !document.hidden){
            const {history:incoming, ...state} = next;
            syncSettings(state);
            setSnapshot(state);
            setLiveRuns(state.live_runs);
            setWaitingJump(undefined);
            phone?.onHealthy?.();
            const session = state.sessions.find(s=>s.id===id);
            if (id && id===activeHistoryIdRef.current && session && incoming?.id===id && Array.isArray(incoming.messages)) {
              const messages = incoming.messages.filter(msg => msg &&
                Object.prototype.hasOwnProperty.call(memberNames,msg.sender) && typeof msg.content==="string");
              setHistory({id,messages,count:session.message_count,edits:session.message_edits,
                loopRevision:session.active_loop?.target.revision});
            } else if (id && id===activeHistoryIdRef.current && shouldReloadHistory(historyRef.current, id, session)) {
              setHistoryRetry((n) => n + 1);
            }
          }
        }catch(e){
          if(!ended && ticket===generation && !document.hidden && (e as {connectionLoss?:boolean})?.connectionLoss)
            phone?.onSyncLoss?.();
        }
      }
      if(!ended && ticket===generation)timer=window.setTimeout(sync,fastPoll?1000:4500);
    }
    const resume=()=>{
      generation++;
      clearTimeout(timer);
      if(!document.hidden) void sync();
    };
    document.addEventListener("visibilitychange",resume);
    window.addEventListener("online",resume);
    window.addEventListener("harness-network",resume);
    timer=window.setTimeout(sync,showSettings?0:fastPoll?1000:4500);
    return ()=>{
      ended=true;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange",resume);
      window.removeEventListener("online",resume);
      window.removeEventListener("harness-network",resume);
    };
  },[showSettings,phone?.ready,phone?.paused,phone?.accounts,fastPoll,phoneSnapshot]);

  const canInterrupt=!phone || phone.tasks && phone.canAct("interrupt");
  const canTakeover=!phone || phone.tasks && phone.canAct("takeover");
  const chatOptions=!phone || phone.chatOptions && (!phone.legacy || !!snapshot?.chat_options);
  const submitTurn=!phone || phone.submitTurn;
  useEffect(()=>{
    if ((phone ? phone.tasks && !phone.paused : options || !!chatMode) && chatOptions && !capabilities.length) void loadModelSettings(false);
  },[phone?.tasks,phone?.paused,chatOptions,options,chatMode]);
  useEffect(()=>{
    if (!phone) return;
    closeChatMenus();
    if (!canInterrupt) setStopRequest(undefined);
    if (!canTakeover) closeTakeoverModal();
    if (!phone.tasks) {
      setAddProjectModal(null);
      setRenameProjectModal(null);
      setConfirmDeleteProject(null);
      setConfirmDeleteSession(null);
      setMoveSessionModal(null);
    }
    if (!phone.canDispatch || phone.workspace) setEditingSteps(false);
    if (phone.workspace) setSendError(error => error === legacyHint || error === keptDraftHint ? null : error);
    if (!phone.ready || !phone.files) setLightboxAtt(null);
    if (!phone.accounts) setShowSettings(false);
  },[phone?.ready,phone?.tasks,phone?.accounts,phone?.files,phone?.canControl,phone?.canDispatch,canInterrupt,canTakeover]);

  const sessions = useMemo(() => (snapshot?.sessions ?? []).map(s => s.search_aliases ? s :
    {...s, title:displayTitle(s.title), search_aliases:[s.title]}), [snapshot?.sessions]);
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

  const query = !phone || phone.ready && sidebar ? search.trim().toLowerCase() : "";
  const matches = query ? sessions.filter(s =>
    matchesSession(s, query) ||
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
    if (!activeSessionId) return null;
    return sessions.find((s) => s.id === activeSessionId) ?? null;
  }, [sessions, activeSessionId]);

  const activeSessionProject = useMemo(() => {
    if (!activeSession?.project_id) return null;
    return projectById[activeSession.project_id] ?? null;
  }, [activeSession, projectById]);

  // If the currently selected session was deleted externally, fall back cleanly
  useEffect(() => {
    if (snapshot && activeSessionId && !activeSession) {
      if (jump) finishJump(jump.seq,"deleted");
      else if (jumpRef.current) setActiveSessionId(null);
      else handleStartNewDraft(null, true);
    }
  }, [snapshot, activeSessionId, activeSession]);

  const effectiveAllowedAgents: AgentKind[] = useMemo(() => {
    if (isDraftNew) {
      return draftAllowed.length > 0 ? draftAllowed : ALL_AGENTS;
    }
    return activeSession ? sessionAgents(activeSession) : ALL_AGENTS;
  }, [isDraftNew, draftAllowed, activeSession]);
  const participants = phoneAgents.filter(a=>effectiveAllowedAgents.includes(a));
  const loopMode = chatOptions && submitTurn && (!phone || phone.loopMode);
  const activeLoop = activeSession?.active_loop;
  const collab = chatOptions && (!phone || phone.collab);
  const customSteps = chatOptions && (!phone || phone.customSteps);
  const steps = draft?.steps?.map(s => participants.includes(s.agent) ? s : {agent:participants[0]}) ??
    [{agent:participants[0]}, {agent:participants[1] ?? participants[0]}];
  const reverseSerial = !phone || phone.reverseSerial;
  const multiMode = activeLoop ? null : chatMode === "Loop" ? (loopMode && participants.length ? chatMode : null) :
    chatMode === "Collab" ? (collab && participants.length ? chatMode : null) :
    chatMode === "Custom" ? (customSteps && participants.length ? chatMode : null) :
    chatOptions && participants.length===2 ? chatMode : null;
  const paired = multiMode==="Loop" || multiMode==="Collab";
  const choices: RoleChoices = {
    execute: roles.execute && participants.includes(roles.execute.agent) ? roles.execute : {agent:participants[0]},
    review: roles.review && participants.includes(roles.review.agent) ? roles.review : {agent:participants[1] ?? participants[0]},
  };
  const composerProject = isDraftNew ? projectById[draftProjectId ?? ""] : activeSessionProject;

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

  const phoneInChat = Boolean(phone?.ready && !showSettings);

  const [history, setHistory] = useState<{
    id: string;
    messages: ChatMessage[];
    count?: number;
    edits?: number;
    loopRevision?: string;
    error?: string;
  } | null>(null);
  const historyRef = useRef(history);
  historyRef.current = history;
  const historyId = phone && !phone.ready ? undefined : activeSession?.id;
  activeHistoryIdRef.current =
    phone && (!phoneInChat || phone.paused) ? undefined : showSettings ? undefined : historyId;
  const messages = history && history.id === historyId ? history.messages : NO_MESSAGES;
  const wasOfflineRef = useRef(Boolean(phone?.offline));
  const wasPausedRef = useRef(Boolean(phone?.paused));
  const wasPhoneInChatRef = useRef(phoneInChat);

  useEffect(() => {
    if (!phone) return;
    const cameOnline = wasOfflineRef.current && !phone.offline;
    const resumedPage = wasPausedRef.current && !phone.paused;
    const enteredChat = !wasPhoneInChatRef.current && phoneInChat;
    wasOfflineRef.current = phone.offline;
    wasPausedRef.current = phone.paused;
    wasPhoneInChatRef.current = phoneInChat;
    if ((cameOnline || resumedPage || enteredChat) && phoneInChat && !phone.paused) {
      if (shouldReloadHistory(historyRef.current, historyId)) {
        setHistoryRetry((n) => n + 1);
      }
    }
  }, [phone?.offline, phone?.paused, phoneInChat, historyId]);

  useEffect(() => {
    if (!historyId || (phone && showSettings)) {
      setHistory(null);
      return;
    }
    let generation = 0;
    const readHistory = () => {
      const ticket=++generation;
      const seq=jumpRef.current?.seq;
      const outdated=()=>ticket!==generation || (seq!==undefined && jumpRef.current?.seq!==seq);
      if (phone && (document.hidden || activeHistoryIdRef.current !== historyId)) return;
      invoke<ChatMessage[]>("get_session_messages", { sessionId: historyId })
        .then(items => {
          if (outdated()) return;
          // Ignore unknown chat records before rendering or fetching their attachments.
          const messages = phone ? items.filter(msg =>
            msg && Object.prototype.hasOwnProperty.call(memberNames, msg.sender) && typeof msg.content === "string"
          ) : items;
          setHistory({ id: historyId, messages, count:activeSession?.message_count, edits:activeSession?.message_edits,
            loopRevision:activeLoop?.target.revision });
        })
        .catch(err => {
          if (outdated()) return;
          if (jump && jump.seq===seq && jump.session===historyId && deferJump(seq,err)) return;
          if (err instanceof WorkspacePaused || (phone && err?.connectionLoss)) return;
          setHistory(prev => ({
            id: historyId,
            messages: prev?.id === historyId ? prev.messages : NO_MESSAGES,
            error: "读取会话失败：" + String(err),
          }));
        });
    };
    // The foreground snapshot checks the message version after authentication.
    // Invalidate an interrupted read without racing that handshake from a hidden chat.
    const onVisibility = () => { if (document.hidden) generation++; };
    if (!phone || !historyRef.current || historyRef.current.error ||
        shouldReloadHistory(historyRef.current, historyId, activeSession ?? undefined)) readHistory();
    if (phone) document.addEventListener("visibilitychange", onVisibility);
    return () => {
      generation++;
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [historyId, activeSession?.message_count, activeSession?.message_edits, activeLoop?.target.revision, phone && showSettings, historyRetry]);

  const activeLiveRuns = useMemo(() => {
    if (isDraftNew || !activeSessionId) return [];
    return liveRuns.filter((r) => r.session_id === activeSessionId);
  }, [liveRuns, activeSessionId, isDraftNew]);

  const context = useMemo(() => contextView(effectiveAllowedAgents, isDraftNew ? null : activeSession,
    isDraftNew ? [] : messages, activeLiveRuns), [effectiveAllowedAgents, activeSession, messages, activeLiveRuns, isDraftNew]);
  const meter = <ContextMeter view={context} {...panelProps("context")} />;

  const activePausedTasks = useMemo(() => {
    if (isDraftNew || !activeSessionId || !snapshot) return [];
    return snapshot.tasks.filter(
      (t) =>
        t.status === "Paused" &&
        t.session_id === activeSessionId &&
        Boolean(t.paused_state)
    );
  }, [snapshot, activeSessionId, isDraftNew]);

  useEffect(() => {
    if ((phone && (!phone.ready || phone.paused || phone.offline || document.hidden || !phoneInChat)) || !activeSession?.id || isDraftNew || showSettings) {
      return;
    }
    const sid = activeSession.id;
    let cancelled = false;
    setSessionBatches((prev) =>
      prev.sessionId === sid
        ? { ...prev, loading: true }
        : { sessionId: sid, items: [], loading: true }
    );
    invoke<SessionBatchItem[]>("get_session_batches", { sessionId: sid })
      .then((items) => {
        if (cancelled) return;
        setSessionBatches({
          sessionId: sid,
          items: Array.isArray(items) ? items : [],
          loading: false,
        });
      })
      .catch((err) => {
        if (cancelled || err instanceof WorkspacePaused || (phone && (document.hidden || err?.connectionLoss))) return;
        setSessionBatches((prev) => ({
          sessionId: sid,
          items: prev.sessionId === sid ? prev.items : [],
          loading: false,
          error: "读取任务批次失败：" + String(err),
        }));
      });
    return () => {
      cancelled = true;
    };
  }, [
    phone?.ready,
    phone?.paused,
    phone?.offline,
    phoneInChat,
    showSettings,
    isDraftNew,
    activeSession?.id,
    activeSession?.running_count,
    activeSession?.queued_count,
    activeSession?.message_count,
    activeSession?.message_edits,
    activeSession?.updated_at,
    activePausedTasks.length,
    activeLiveRuns.length,
    batchRefresh,
  ]);

  const activeSessionBatchView = useMemo(() => {
    if (!activeSession || sessionBatches.sessionId !== activeSession.id) {
      return {
        batches: [] as SessionBatchItem[],
        selected: undefined as SessionBatchItem | undefined,
      };
    }
    return selectSessionBatch(sessionBatches.items, activeSession.id, null, phone?.canAct ?? (() => true));
  }, [phone, activeSession, sessionBatches]);
  const currentBatches = activeSessionBatchView.batches;
  const activeQueuedBatches = useMemo(
    () => currentBatches.filter((b) => b.status === "queued"),
    [currentBatches]
  );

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

  const streamVisible = !showSettings && !isDraftNew && (!phone || phoneInChat);
  useEffect(() => {
    if (isDraftNew || !activeSessionId) {
      setReadingHistory(false);
      return;
    }
    const saved = scrollPositionsRef.current.get(activeSessionId);
    setReadingHistory(Boolean(saved?.readingHistory));
  }, [activeSessionId, isDraftNew]);

  useEffect(() => {
    if (!streamVisible) {
      wasStreamVisibleRef.current = false;
      return;
    }
    if (!wasStreamVisibleRef.current) {
      wasStreamVisibleRef.current = true;
      streamMountGenRef.current += 1;
    }
    const el = streamRef.current;
    if (!el || !activeSessionId) return;
    if (jump && jump.session === historyId) return;
    const loaded = Boolean(history && history.id === historyId && !history.error);
    const restoreKey = `${streamMountGenRef.current}:${activeSessionId}:${loaded ? 1 : 0}:${messages.length > 0 ? 1 : 0}`;
    if (lastRestoredKeyRef.current === restoreKey) return;
    lastRestoredKeyRef.current = restoreKey;
    const saved = scrollPositionsRef.current.get(activeSessionId);
    const plan = resolveRemountScroll(saved, {
      scrollHeight: el.scrollHeight,
      clientHeight: el.clientHeight,
    });
    if (!plan.toBottom) {
      el.scrollTop = plan.top;
      setReadingHistory(plan.readingHistory);
    } else {
      el.scrollTop = el.scrollHeight;
      setReadingHistory(false);
      messagesEndRef.current?.scrollIntoView({ behavior: phone ? "instant" : "smooth", block: "end" });
    }
  }, [
    streamVisible,
    activeSessionId,
    historyId,
    history?.id,
    history?.error,
    messages.length,
    phone,
  ]);

  useEffect(() => {
    if (!streamVisible || readingHistory || jump) return;
    // Expanding a timeline increases scrollHeight without firing a scroll event.
    const stream = streamRef.current;
    if (stream && stream.scrollHeight - stream.scrollTop - stream.clientHeight > 64 &&
        stream.querySelector(".ag-step-list")) return;
    messagesEndRef.current?.scrollIntoView({ behavior: phone ? "instant" : "smooth", block: "end" });
  }, [
    streamVisible,
    readingHistory,
    activeSessionId,
    messages.length,
    activeLiveRuns.length,
    activePausedTasks.length,
    activeQueuedBatches.length,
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

  const logItems = currentBatches.filter(item => item.batch);
  // A controlled Select can unmount without firing onOpenChange(false).
  const pickerMounted = picker === "rounds" ? !showSettings && (!phone || phone.composer) && multiMode === "Loop" && !!selectedAgent
    : picker === "logs" ? logBatch !== null && !!activeSession && logItems.length > 0
    : !!takeoverModal;
  if (picker && (phone?.paused || !pickerMounted)) setPicker(null);

  useEffect(() => {
    if (!takeoverFeedback) return;
    const timer = window.setTimeout(() => setTakeoverFeedback(""), 5000);
    return () => window.clearTimeout(timer);
  }, [takeoverFeedback]);
  useEffect(() => setTakeoverFeedback(""), [activeSessionId]);

  const modalOpen=!!(leaveChat || logBatch !== null || lightboxAtt || confirmInterruptModal || takeoverModal || sessionMenu || confirmDeleteSession ||
    confirmDeleteProject || addProjectModal || renameProjectModal || moveSessionModal);
  function closeLayer() {
    const dialog=document.querySelector<HTMLDialogElement>(".phone-workspace dialog[open]");
    if (picker) setPicker(null);
    else if (dialog) dialog.close();
    else if (leaveChat) { setLeaveChat(null); cancelJump(); }
    else if (lightboxAtt) setLightboxAtt(null);
    else if (logBatch !== null) setLogBatch(null);
    else if (confirmInterruptModal) { if(!interrupting) setStopRequest(undefined); }
    else if (takeoverModal) { if(!submittingTakeover) closeTakeoverModal(); }
    else if (sessionMenu) setSessionMenu(null);
    else if (confirmDeleteSession) setConfirmDeleteSession(null);
    else if (confirmDeleteProject) setConfirmDeleteProject(null);
    else if (addProjectModal) setAddProjectModal(null);
    else if (renameProjectModal) setRenameProjectModal(null);
    else if (moveSessionModal) setMoveSessionModal(null);
    else if (editingSteps) closeSteps();
    else if (panel) setPanel(null);
    else if (sidebar && search) setSearch("");
    else if (sidebar) setSidebar(false);
    else if (phone && showSettings) setShowSettings(false);
    else if (phone && !isDraftNew) handleStartNewDraft();
    else return false;
    return true;
  }
  usePhoneBack(closeLayer, !!phone && !phone.paused && (modalOpen || sidebar || !!panel || !!picker || editingSteps || showSettings || !isDraftNew));
  function openDrawer() {
    closeChatMenus();
    setSearch("");
    setSidebar(true);
  }
  const swipe=useDrawerSwipe(!!phone && !phone.paused && !modalOpen && !panel && !picker && !editingSteps && (!showSettings || sidebar),
    sidebar, ()=>sidebar ? setSidebar(false) : openDrawer());

  function openSteps(overrideMode?: ChatMode | null) {
    const mode = overrideMode !== undefined ? overrideMode : chatMode;
    if (mode === "Loop" || mode === "Collab" || mode === "Custom") {
      setSendError(legacyHint);
      return;
    }
    phone?.clearDispatchTarget?.();
    closeChatMenus();
    setEditingSteps(true);
  }
  async function closeSteps() {
    if (await stepControlCanLeave.current?.(true) !== false) setEditingSteps(false);
  }

  useEffect(() => {
    if (phone || (!modalOpen && !panel && !picker)) return;
    const onKey = (e: KeyboardEvent) => {
      if (isLayerEscape(e) && closeLayer()) e.preventDefault();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [
    panel,
    picker,
    leaveChat,
    lightboxAtt,
    logBatch,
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
    const sr = payload.semantic_router ?? {
      enabled: true,
      agent: "DeepSeek",
      model: "deepseek-flash",
    };
    setSemanticRouterDraft(sr);
    setWatchdogEnabledDraft(payload.watchdog_enabled ?? true);
    setLlmParserFallbackDraft(payload.llm_parser_fallback_enabled ?? false);
    setRolesFilePath(payload.roles_file_path);
  };

  const loadModelSettings = async (refresh: boolean) => {
    setLoadingCaps(true);
    setModelSaveError(null);
    try {
      const payload = await invoke<ModelSettingsPayload>("get_model_settings", {
        refresh,
      });
      if (!modelEdited.current) applyLoadedPayload(payload);
    } catch (err) {
      setModelSaveError(`加载模型配置失败: ${String(err)}`);
    } finally {
      setLoadingCaps(false);
    }
  };

  // Read saved preferences without re-querying provider capabilities or replacing an open edit.
  useEffect(() => {
    if (!showSettings || loadingCaps || phone?.paused || phone?.offline) return;
    let closed = false, reading = false;
    const timer = window.setInterval(async () => {
      if (document.hidden || reading || modelEdited.current) return;
      reading = true;
      try {
        const saved = await invoke<ModelSettingsPayload>("get_model_settings", {refresh:false});
        if (!closed && !modelEdited.current && saved.revision !== modelRevision) {
          applyLoadedPayload(saved);
          setModelSaveMsg(null);
        }
      } catch (err) {
        if (!closed && !document.hidden) setModelSaveError(`读取模型配置失败: ${String(err)}`);
      } finally { reading = false; }
    }, 5000);
    return () => { closed = true; window.clearInterval(timer); };
  }, [showSettings, loadingCaps, phone?.paused, phone?.offline, invoke, modelRevision]);

  const handleToggleSettings = () => {
    if(phone && !phone.accounts) return;
    cancelJump();
    setSidebar(false);
    closeChatMenus();
    setShowSettings((prev) => {
      const next = !prev;
      if (next) {
        modelEdited.current = null;
        setModelSaveMsg(null);
        setModelSaveError(null);
        setModelWarnings([]);
        setPermSaveMessage(null);
        if(!phone) void loadModelSettings(false).then(() => loadModelSettings(true));
      }
      return next;
    });
  };

  const hasUnsubmittedInput = phone && (listening || takeoverModal?.extra);

  const handleStartNewDraft = (projectId: string | null = null, discard = false) => {
    if (!discard && (!isDraftNew || projectId!==draftOrigin) && hasUnsubmittedInput) {
      setLeaveChat(() => () => handleStartNewDraft(projectId, true));
      return;
    }
    cancelJump();
    if (phone?.dispatchTarget) phone.clearDispatchTarget?.();
    setSidebar(false);
    setMissingAlert("");
    setLogBatch(null);
    setJump(null);
    closeChatMenus();
    setSelectedAgent("Auto");
    composerRevision.current++;
    setOverrides({});
    setRoles({});
    setChatMode(null);
    if (phone) {
      setStopRequest(undefined);
      closeTakeoverModal();
      setEditingSteps(false);
      setReadingHistory(false);
    }
    setShowSettings(false);
    setActiveSessionId(null);
    setDraftAllowed(phone ? phoneAgents : ALL_AGENTS);
    setDraftOrigin(projectId);
    setDraftProjectId(projectId);
    setSendError(null);
    if (!phone && isDraftNew) editDraft(() => ({ text: "", files: [] }));
  };

  const desktopAlerts = useTaskAlerts(phone ? undefined : snapshot?.sessions,
    liveRuns.map(r => r.pending_approval?.request_id).join(","), !!phone);
  const alerts = phone ? {
    ...desktopAlerts,
    unread:mobileAlerts.filter(a=>phone.unread.includes(a.id)),
    readAlert:phone.read,
    readSession:(id:string)=>mobileAlerts.filter(a=>a.session===id&&phone.unread.includes(a.id)&&complete(a))
      .forEach(a=>phone.read(identity(a,phone.instanceId)))
  } : desktopAlerts;
  const activeJump = phone ? phone.target : desktopAlerts.activeJump;
  const jumpRef=useRef(activeJump);
  jumpRef.current=activeJump;
  function finishJump(seq:number, result?:JumpResult, deleted:"会话" | "内容"="会话") {
    const active=jumpRef.current;
    if (!active || active.seq!==seq) return;
    jumpRef.current=undefined;
    if (result==="matched") {
      lastRestoredKeyRef.current = [streamMountGenRef.current, activeSessionId, 1, messages.length > 0 ? 1 : 0].join(":");
      const stream = streamRef.current;
      setReadingHistory(!!stream && stream.scrollHeight - stream.scrollTop - stream.clientHeight > 64);
      alerts.readAlert(active.target);
    } else if (result) {
      setShowSettings(false);
      closeChatMenus();
      setLogBatch(null);
      setSearch("");
      setSidebar(true);
      if (result==="deleted") setActiveSessionId(null);
      setMissingAlert(result==="deleted" ? `通知对应的${deleted}已删除，已返回对话列表。` :
        result==="unlocatable" ? "定位证据不足，请在对话中查看。" :
        complete(active.target) ? "该通知对应的状态已更新，请查看最新进展。" :
        "旧通知缺少定位版本信息，请查看最新对话状态。");
    }
    setJump(null);
    setWaitingJump(undefined);
    if (phone) phone.consumed(seq);
    else desktopAlerts.finishJump(seq);
  }
  function cancelJump() {
    if (jumpRef.current) finishJump(jumpRef.current.seq);
  }
  // Keep the active FIFO ticket until a successful snapshot, even if this is
  // the first failed request and the connection still reads as online.
  function deferJump(seq:number, error:unknown) {
    if (!phone || jumpRef.current?.seq!==seq || !waitForJumpSync(error,phone.onSyncLoss)) return false;
    setWaitingJump(seq);
    setJump(null);
    return true;
  }
  function lookupFailed(seq:number, error:unknown) {
    if (!deferJump(seq,error)) finishJump(seq,"unlocatable");
  }
  async function lookupClick(active:ActiveJump,current:()=>boolean,session?:string) {
    const {seq,target:clicked}=active;
    if (!complete(clicked) || clicked.scope!==phone?.instanceId) {
      finishJump(seq,"stale");
      return;
    }
    // A cold-start snapshot may already include the exact target. Recheck it
    // directly, and always recheck after history loads (even for equal tokens).
    const targeted=phone && snapshot?.alert_lookup && (session || snapshot.alerts?.some(
      row=>matchesAlert(clicked,row.session,row,phone.instanceId)));
    const fresh=targeted ? snapshot : await readSnapshot(current);
    if (!current()) return;
    if (!fresh) return finishJump(seq,"unlocatable");
    const rows=phone ? fresh.alerts : await desktopAlerts.refreshAlerts(current);
    if (!current()) return;
    const listed=rows?.find(a=>a.id===clicked.id);
    const result=(!targeted && listed) || (!phone || fresh.alert_lookup
      ? await invoke<AlertLookup>("get_task_alert",{id:clicked.id,
          rejectedMessage:clicked.kind==="rejected" ? clicked.message : undefined}) : null);
    if (!current()) return;
    const row=resolveAlertClick(clicked,fresh.sessions,result,phone?.instanceId,session);
    if (typeof row==="string") return finishJump(seq,row);
    return {...row,lookedUp:!listed};
  }
  const jumpWaiting=!!activeJump && (!jumpReady(!!snapshot,phone) || waitingJump===activeJump.seq);
  useEffect(()=>{
    if (!activeJump) { setJump(null); return; }
    if (jumpWaiting) return;
    const timer=window.setTimeout(()=>finishJump(activeJump.seq,"unlocatable"),60000);
    return ()=>clearTimeout(timer);
  },[activeJump,jumpWaiting]);
  useEffect(()=>{
    if (!activeJump || jump || jumpWaiting || (phone && editingSteps)) return;
    const {seq}=activeJump;
    let cancelled=false;
    const current=()=>!cancelled && jumpRef.current?.seq===seq;
    void lookupClick(activeJump,current).then(row=>{
      if (row && current()) handleSelectSession(row.session,{...row,seq});
    }).catch(err=>{ if(current()) lookupFailed(seq,err); });
    return ()=>{cancelled=true};
  },[activeJump,Boolean(snapshot),jump,jumpWaiting,phone?.paused,phone?.ready,editingSteps,invoke]);
  useEffect(() => {
    const dt = phone?.dispatchTarget;
    if (!phone?.ready || phone.paused || !dt || !snapshot) return;
    const targetId = resolveDispatchSession(dt, snapshot);
    if (targetId) {
      phone.clearDispatchTarget?.();
      handleSelectSession(targetId, undefined, true);
    }
  }, [phone?.dispatchTarget, phone?.ready, phone?.paused, snapshot]);
  useEffect(() => {
    const dt = phone?.dispatchTarget;
    if (!phone?.ready || phone.paused || !dt) return;
    let cancelled = false;
    let retryTimer: number | undefined;
    const lookupBatchSession = async (batchId: string): Promise<string | undefined> => {
      if (!/^[0-9a-f]{64}$/.test(batchId)) return undefined;
      const reply = await runSerialized(() =>
        native<{ state: string; page?: { data?: { id: string; session_id?: string } } }>("connection", {
          action: "tasks",
          query: { id: batchId, batch: "", cursor: "", status: "", project: "", task: "", etag: "" },
        })
      );
      if (reply.page?.data?.id === batchId) return reply.page.data.session_id || undefined;
      if (reply.state === "missing") return undefined;
      throw new Error(reply.state || "lookup_failed");
    };
    async function openDispatched() {
      const res = await resolveDispatchedTarget({
        target: dt!,
        cachedSnapshot: snapshotRef.current,
        refreshSnapshot: () => invoke<AppSnapshot>("get_snapshot"),
        lookupBatchSession,
      });
      if (cancelled) return;
      if (res.refreshed && res.snapshot) {
        syncSettings(res.snapshot);
        setSnapshot(res.snapshot);
        setLiveRuns(res.snapshot.live_runs);
        phone?.onHealthy?.();
      }
      if (res.outcome.kind === "open") {
        phone?.clearDispatchTarget?.();
        handleSelectSession(res.outcome.sessionId, undefined, true);
      } else if (res.outcome.kind === "fallback") {
        phone?.clearDispatchTarget?.();
        setShowSettings(false);
        openDrawer();
      } else {
        retryTimer = window.setTimeout(() => setDispatchRetry((n) => n + 1), 1500);
      }
    }
    void openDispatched();
    return () => {
      cancelled = true;
      if (retryTimer !== undefined) clearTimeout(retryTimer);
    };
  }, [phone?.dispatchTarget?.seq, phone?.ready, phone?.paused, dispatchRetry]);
  // A snapshot can change the history while the second lookup is in flight.
  // Wait for the matching load and only reveal against the array we checked.
  const loadedForJump = history?.id===historyId && history?.count===activeSession?.message_count &&
    history?.edits===activeSession?.message_edits && !history?.error;
  const verifiedJump = loadedForJump && jump?.verifiedHistory===messages ? jump : null;
  useEffect(() => {
    if (!activeJump || !jump || jump.seq!==activeJump.seq || phone?.paused || jumpWaiting) return;
    const {seq}=activeJump;
    if (jump.session!==historyId || showSettings) return finishJump(seq);
    if (!history || history.id!==historyId) return;
    if (history.error) return finishJump(seq,"unlocatable");
    if (loadedForJump && !verifiedJump) {
      // Requery after loading history. A quota check may have replaced the
      // checkpoint without changing the popup token.
      let cancelled=false;
      const current=()=>!cancelled && jumpRef.current?.seq===seq;
      void lookupClick(activeJump,current,jump.session).then(row=>{
        if (row && current()) setJump({...row,seq,verifiedHistory:messages});
      }).catch(err=>{ if(current()) lookupFailed(seq,err); });
      return ()=>{cancelled=true};
    }
  }, [activeJump,jump,jumpWaiting,history,historyId,loadedForJump,verifiedJump,phone?.paused,showSettings,invoke]);
  // Unrelated progress updates must neither extend the frame budget nor leave
  // the final check looking at a superseded card or alert.
  const rendered = {activePausedTasks,activeLiveRuns,mobileAlerts};
  const latestRender = useRef(rendered);
  React.useLayoutEffect(()=>{latestRender.current=rendered;});
  React.useLayoutEffect(() => {
    const jump=verifiedJump;
    if (!activeJump || !jump || jump.seq!==activeJump.seq || phone?.paused || jumpWaiting ||
      history?.id!==jump.session || showSettings) return;
    const {seq,target}=activeJump;
    return seekVisible(()=>{
      if (jumpRef.current?.seq!==seq || activeHistoryIdRef.current!==jump.session) return "stale";
      if (document.hidden || !streamRef.current) return;
      const {activePausedTasks,activeLiveRuns,mobileAlerts}=latestRender.current;
      const latest=phone ? mobileAlerts.find(t=>t.id===target.id) : desktopAlerts.currentAlert(target.id);
      // A full phone window may exclude an older result. In that case lookupClick
      // already checked it separately with get_task_alert.
      if (!matchesAlert(target,jump.session,latest ?? (jump.lookedUp ? jump : undefined),phone?.instanceId))
        return "stale";
      if (target.kind==="takeover") {
        if (!activePausedTasks.some(t=>t.task_id===jump.task && sameTarget(target,{...target,pause:t.target}))) return "stale";
      } else if (target.kind==="approval") {
        if (!activeLiveRuns.some(r=>r.task_id===jump.task && r.pending_approval?.request_id===target.request)) return "stale";
      } else if (!messages.some(m=>m.id===target.message)) {
        return messages.length===activeSession?.message_count ? "deleted" : "unlocatable";
      }
      const nodes=streamRef.current.querySelectorAll<HTMLElement>("[data-alert-message],[data-alert-request],[data-alert-paused]");
      if (revealAlert(jump,Array.from(nodes))) return "matched";
    },result=>finishJump(seq,result,"内容"));
  }, [activeJump,verifiedJump,jumpWaiting,historyId,phone?.paused,phone?.instanceId,showSettings]);

  function handleSelectSession(sessionId: string, notification?: Jump, fromDispatch = false, discard = false) {
    if (!discard && activeSessionId !== sessionId && hasUnsubmittedInput) {
      setLeaveChat(() => () => {
        if (!notification || jumpRef.current?.seq === notification.seq)
          handleSelectSession(sessionId, notification, fromDispatch, true);
      });
      return;
    }
    if (!notification) cancelJump();
    if (!fromDispatch && phone?.dispatchTarget) phone.clearDispatchTarget?.();
    setSidebar(false);
    closeChatMenus();
    setSessionMenu(null);
    if (activeSessionId !== sessionId) {
      composerRevision.current++;
      setSelectedAgent("Auto");
    }
    if (activeSessionId !== sessionId) { setOverrides({}); setChatMode(null); setRoles({}); }
    if (phone && activeSessionId !== sessionId) {
      setStopRequest(undefined);
      closeTakeoverModal();
    }
    if (phone) {
      setEditingSteps(false);
      if (shouldReloadHistory(historyRef.current, sessionId)) {
        setHistoryRetry((n) => n + 1);
      }
    }
    setMissingAlert("");
    if (!notification) alerts.readSession(sessionId);
    else {
      setHistory(null);
      setHistoryRetry(n=>n+1);
      setStopRequest(undefined);
      closeTakeoverModal();
    }
    setLogBatch(null);
    setJump(notification ?? null);
    setShowSettings(false);
    setActiveSessionId(sessionId);
    setSendError(null);
  }

  const handleLoadBatchLogs = async (batchId: string) => {
    if (!batchId) return;
    setBatchLogs((prev) => ({
      ...prev,
      [batchId]: { lines: prev[batchId]?.lines ?? [], loading: true },
    }));
    try {
      const lines = await invoke<string[]>(phone ? "task_logs" : "get_task_logs", { batch: batchId });
      setBatchLogs((prev) => ({
        ...prev,
        [batchId]: { lines: lines.length ? lines.map(line=>systemText(line,currentBatches.find(b=>b.batch===batchId)?.task)) : ["暂无日志"], loading: false },
      }));
    } catch (err) {
      setBatchLogs((prev) => ({
        ...prev,
        [batchId]: { lines: [String(err)], loading: false },
      }));
    }
  };

  const refreshActiveConversation = () => {
    setBatchRefresh((n) => n + 1);
    if (phone && (!phone.ready || phone.paused)) return;
    return readSnapshot().catch(() => undefined);
  };

  const batchName = (item: SessionBatchItem) => [displayTitle(item.title || activeSession?.title || item.session, item.task),
    item.steps?.map(step=>step.agent).join(" → ")].filter(Boolean).join(" · ");
  const report = phone && batchReport(logItems.find(item=>item.batch===logBatch),phone);
  const openLogs = (id = logItems[0]?.batch) => {
    closeChatMenus();
    setLogBatch(id || "");
    if (id) void handleLoadBatchLogs(id);
  };
  const pauseQueue = async (item: SessionBatchItem) => {
    try {
      if (phone) await runBatchAction(item, "pause");
      else {
        batchAction(item, "pause");
        await invoke("pause_queued_batch", {batch:item.id, revision:item.revision, expected:item.expected});
      }
    } catch (error) { setSendError(String(error)); }
    refreshActiveConversation();
  };

  const handleToggleDraftAgent = (agent: AgentKind) => {
    if (chatMode === "Parallel") setChatMode(null);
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
      scrollPositionsRef.current.delete(targetId);
      setSnapshot(updated);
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

    const sent = new Map(edited.current);
    const fields = target === "perm" ? ["permission_mode"] : [...sent.keys()];
    try {
      const updated = await invoke<AppSnapshot>("save_settings", { config: payload, fields });
      setSnapshot(updated);
      if (target === "basic") {
        for (const [key, edit] of sent) {
          if (edited.current.get(key) === edit) edited.current.delete(key);
        }
      }
      syncSettings(updated);
      if (target === "basic") {
        setSaveMessage("已保存");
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
    void persistConfig(mode, "perm");
  };

  const handleRouterAgentChange = (newAgent: string) => {
    markModelEdited();
    const cap = capabilities.find((c) => c.name === newAgent);
    const defaultModel =
      newAgent === "DeepSeek" && (!cap || cap.models.includes("deepseek-flash"))
        ? "deepseek-flash"
        : cap?.models[0] || "";
    setSemanticRouterDraft((prev) => ({
      ...prev,
      agent: newAgent,
      model: defaultModel,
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
      await saveModelDraft(modelEdited, () => invoke<SaveModelResult>("save_model_settings", {
        revision: modelRevision,
        selections: payload,
        semanticRouter: routerPayload,
        watchdogEnabled: watchdogEnabledDraft,
        llmParserFallbackEnabled: llmParserFallbackDraft,
      }), (revision, selections) => {
        setModelRevision(revision);
        setLoadedSelections(selections);
      }, result => {
        applyLoadedPayload(result.payload);
        setModelWarnings(result.warnings);
        setModelSaveMsg("已保存到 agent-roles.json 并立即生效");
      });
    } catch (err) {
      setModelSaveError(`保存失败: ${String(err)}`);
    }
  };

  const addFilesToPending = async (files: FileList | File[]) => {
    if (phone && !phone.chatAttachments) return;
    const composer = composerRevision.current;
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
        if (composer === composerRevision.current) setSendError(String(err));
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
    const composer = composerRevision.current;
    setListening(true);
    setSendError(null);
    try {
      const words = await native<string>("voice_input");
      if (words && composer === composerRevision.current) setInputText(text=>text+words);
    } catch (e) {
      if (composer === composerRevision.current) setSendError(String(e));
    } finally { setListening(false); }
  }

  // Keep only the opaque request key across reconnects. A lost response is
  // resolved by a read, including after the app is remounted on the same device.
  const receiptScope = "turn:" + JSON.stringify([phone ? phone.instanceId : "desktop",phone?.receiptScope,draftKey]);
  const pendingTurn = useRef(new Map<string, (r: SendMessageResult) => void>());
  const [checkingTurn, setCheckingTurn] = useState(0);
  const lookupTurn = async () => {
    const key = localStorage.getItem(receiptScope);
    if (!key) return;
    const request = receiptRequest(submitTurn && key !== "legacy", key);
    try {
      if (request.command === "get_snapshot") {
        setSnapshot(await invoke<AppSnapshot>(request.command));
        setSendError("上次发送未收到回执，请核对对话。未自动重发。");
        localStorage.removeItem(receiptScope);
        editDraft(d=>({...d,sent:undefined}));
        return;
      }
      const result = await invoke<SendMessageResult | null>(request.command, request.args);
      if (localStorage.getItem(receiptScope) !== key) return;
      if (result) {
        const finish = pendingTurn.current.get(receiptScope);
        if (finish) finish(result);
        else setSnapshot(result.snapshot);
        setSendError(null);
      } else {
        setSendError("未查到上次发送的回执，请核对对话。未自动重发。");
        editDraft(d=>({...d,sent:undefined}));
      }
      localStorage.removeItem(receiptScope);
      pendingTurn.current.delete(receiptScope);
    } catch {
      setSendError("回执暂时无法查询，重连后将继续核对，未重发。");
    }
  };
  useEffect(()=>{
    if (!sending && (!phone || phone.tasks && !phone.paused && !phone.offline)) void lookupTurn();
  },[receiptScope,phone?.offline,phone?.paused,phone?.tasks,checkingTurn,invoke]);

  const handleSendMessage = async () => {
    if (chatUnavailable || phone?.offline) return;
    if (phone && !phone.chatAttachments && pendingFiles.length) {
      setSendError("当前连接不支持发送附件，请先移除附件再发送。");
      return;
    }
    if (phone && !phone.tasks) {
      if (phone.ready && phone.canControl) setPanel("options");
      else if (phone.canDispatch) openSteps();
      else phone.open("connection");
      return;
    }
    if (localStorage.getItem(receiptScope)) {
      await lookupTurn();
      return;
    }
    const composer = composerRevision.current;
    const trimmed = inputText.trim();
    if ((!trimmed && pendingFiles.length === 0) || sending) {
      return;
    }
    setSending(true);
    editDraft(d=>({...d,sent:Array.from(d.text,()=>true)}));
    if (phone) {
      if (activeSessionId) {
        scrollPositionsRef.current.set(activeSessionId, {
          top: streamRef.current?.scrollHeight ?? 0,
          readingHistory: false,
        });
      }
      setReadingHistory(false);
    }
    setSendError(null);

    const uploads: AttachmentUpload[] = pendingFiles.map((f) => ({
      file_name: f.file_name,
      mime_type: f.mime_type,
      data_base64: f.data_base64,
    }));

    const finish = (result: SendMessageResult) => {
      setSnapshot(result.snapshot);
      if (multiMode==="Loop" && composer===composerRevision.current) setChatMode(null);
      const createdHere = isDraftNew && composer === composerRevision.current;
      editDraft(d => ({
        steps: d.steps,
        text: Array.from(d.text).filter((_,i)=>!d.sent?.[i]).join(""),
        files: d.files.filter(file => !pendingFiles.includes(file)),
      }), createdHere ? "session:" + result.session_id : undefined);
      // Write receipts omit live_runs. Keep other cards until get_snapshot refreshes them.
      if (createdHere) {
        setActiveSessionId(result.session_id);
        closeChatMenus();
        if (draftProjectId) {
          setCollapsedProjects((prev) => ({ ...prev, [draftProjectId]: false }));
        }
      }
    };
    const key = submitTurn ? Array.from(crypto.getRandomValues(new Uint8Array(16)), b=>b.toString(16).padStart(2,"0")).join("") : "legacy";
    try {
      const request = chatRequest({submitTurn,chatOptions,reverseSerial,collab,loopMode,customSteps}, activeLoop ? null : chatMode, {
        sessionId: activeSessionId,
        newSessionTitle: null,
        newSessionAllowedAgents: isDraftNew ? effectiveAllowedAgents : null,
        newSessionProjectId: isDraftNew ? draftProjectId : null,
        content: trimmed,
        selectedAgent: selectedAgent === null ? null : multiMode ? "All" : selectedAgent,
        ...(chatOptions && selectedAgent && {
          chatOptions: {
            mode: multiMode ?? undefined,
            ...(multiMode==="Custom" && {custom_steps:steps}),
            ...(paired && {roles:choices}),
            ...(multiMode==="Loop" && {max_rounds:maxRounds}),
            selections: paired || multiMode==="Custom" || activeLoop ? {} : Object.fromEntries(effectiveAllowedAgents.filter(a=>overrides[a] &&
              (multiMode ? phoneAgents.includes(a) : selectedAgent==="Auto" || selectedAgent===a))
              .map(a=>[a,overrides[a]])),
          },
        }),
        attachments: uploads,
      }, key);
      localStorage.setItem(receiptScope, key);
      const result = await invoke<SendMessageResult>(request.command, request.args);
      localStorage.removeItem(receiptScope);
      finish(result);
    } catch (err) {
      if (err instanceof Error && "unconfirmed" in err) {
        if (submitTurn) pendingTurn.current.set(receiptScope, finish);
        setCheckingTurn(n=>n+1);
        return;
      }
      localStorage.removeItem(receiptScope);
      editDraft(d=>({...d,sent:undefined}));
      if (composer !== composerRevision.current) return;
      const msg = String(err);
      setSendError(`发送失败: ${msg}`);
    } finally {
      setSending(false);
    }
  };

  const sendLoopAction = async (kind:LoopAction) => {
    if (!loopMode || !activeLoop || !activeSessionId || sending || phone?.offline) return;
    if (localStorage.getItem(receiptScope)) { await lookupTurn(); return; }
    const key=Array.from(crypto.getRandomValues(new Uint8Array(16)), b=>b.toString(16).padStart(2,"0")).join("");
    setSending(true);
    setSendError(null);
    try {
      localStorage.setItem(receiptScope,key);
      const result=await invoke<SendMessageResult>("submit_turn",{clientRequestKey:key,turn:{
        sessionId:activeSessionId,content:"",selectedAgent:null,
        chatOptions:{loop_action:{kind,target:activeLoop.target}}
      }});
      setSnapshot(result.snapshot);
      localStorage.removeItem(receiptScope);
    } catch (err) {
      if (err instanceof Error && "unconfirmed" in err) setCheckingTurn(n=>n+1);
      else { localStorage.removeItem(receiptScope); setSendError(String(err)); }
    } finally {
      setSending(false);
      void refreshActiveConversation();
    }
  };

  const selectStop = async (run = activeLiveRuns[0]) => {
    if (!activeSession) return;
    let session = activeSession;
    // The send receipt can precede registration of the routing token.
    if (!run && !session.route_key) {
      const fresh = await refreshActiveConversation();
      if (activeHistoryIdRef.current !== session.id) return;
      session = fresh?.sessions.find(s => s.id === session.id) ?? session;
    }
    try {
      setStopRequest(interruptRequest(session, run, currentBatches));
    } catch (error) {
      setSendError(String(error));
      if (run) void refreshActiveConversation();
    }
  };

  const pauseLive = async (run: LiveStepRun) => {
    setSendError(null);
    try {
      if (phone) await runBatchAction(run.target, "pauseLive");
      else {
        batchAction(run.target, "pauseLive");
        await invoke("interrupt_session", {sessionId:run.session_id, target:run.target, pause:true});
      }
    } catch (error) { setSendError(String(error)); }
    refreshActiveConversation();
  };

  const handleConfirmInterrupt = async () => {
    if (!canInterrupt || !stopRequest || stopRequest.sessionId !== activeSessionId || interrupting) return;
    setInterrupting(true);
    setSendError(null);
    try {
      if (phone && "target" in stopRequest) {
        await runBatchAction(stopRequest.target, "interrupt");
      } else {
        await invoke("interrupt_session", stopRequest);
      }
    } catch (err) {
      setSendError(`打断失败: ${String(err)}`);
    } finally {
      setStopRequest(undefined);
      setInterrupting(false);
      void refreshActiveConversation();
    }
  };

  const stopQuotaRecovery = async (task: TaskRecord, cancel: boolean) => {
    if (!task.session_id) { setSendError("缺少会话信息，请刷新对话后再试。"); return; }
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
        const savedModel = takeoverDefault(prev.paused, prev.agent, built);
        let nextModel = prev.model;
        if (!nextModel && !phone && !step?.role && liveModels.length) {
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
          } else if (!nextEffort && !phone && !step?.role) {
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
    if (!paused || !task.target?.batch || !task.target.revision || !task.target.step) {
      setSendError("缺少接手步骤的信息，请刷新对话后再试。");
      return;
    }
    const step = paused.task.steps[paused.failed_step_pos];
    const originalAgent = step?.agent ?? paused.failed_agent;
    const preferredAgent = effectiveAllowedAgents.includes(originalAgent) ? originalAgent : effectiveAllowedAgents[0];
    if (!preferredAgent) { setTakeoverFeedback("本会话没有可用的接手成员。"); return; }
    setSendError(null);
    const cap = capabilities.find((c) => c.agent === preferredAgent);
    const liveModels = takeoverLiveModels(cap);
    const model =
      (preferredAgent===originalAgent && step?.model?.trim()) ||
      (liveModels.length ? loadedSelections[agentDisplayName(preferredAgent)]?.model || liveModels[0] : "") ||
      "";
    // Leaving a role's effort unset preserves the requested level as well as the mapping.
    const effort = step?.role ? "" :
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
      if (step?.role && prev.agent !== agent) return {...prev, agent, model:"", effort:""};
      const savedModel = takeoverDefault(prev.paused, agent, loadedSelections);
      const defaultForAgent =
        origModel ||
        (liveModels.length
          ? (savedModel && liveModels.includes(savedModel) ? savedModel : liveModels[0])
          : "");
      const nextModel = model !== undefined ? model : phone ? "" : defaultForAgent;
      const effectiveModel = nextModel.trim() || origModel || savedModel;
      const available = takeoverLiveEfforts(cap, effectiveModel);
      const effort =
        !prev.effort && (step?.role || !nextModel && phone)
          ? ""
          : available.includes(prev.effort)
          ? prev.effort
          : available.length
          ? pickTakeoverDefaultEffort(cap, effectiveModel)
          : "";
      return { ...prev, agent, model: nextModel, effort };
    });
  };

  const resumePending = async (task: TaskRecord, item: SessionBatchItem) => {
    setSubmittingTakeover(true);
    setSendError(null);
    try {
      if (phone) {
        const scope = "resume:" + JSON.stringify([phone.instanceId,phone.receiptScope,item.id,item.revision]);
        await runBatchAction(item, "resume", undefined, scope);
      } else {
        batchAction(item, "resume");
        setSnapshot(await invoke<AppSnapshot>("takeover_paused_task", {
          sessionId:task.session_id, taskId:task.task_id, target:task.target,
          agent:item.original?.agent, resumePending:true,
        }));
      }
      refreshActiveConversation();
    } catch (error) {
      setSendError(String(error));
    } finally {
      setSubmittingTakeover(false);
    }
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
      if (phone?.submitTurn) {
        const {batch,revision,step} = takeoverModal.task.target;
        const scope = "takeover:" + JSON.stringify([phone.instanceId,phone.receiptScope,batch,revision]);
        await runBatchAction({id:batch,revision,expected:step}, "takeover", {
          agent:takeoverModal.agent, model:takeoverModal.model.trim() || undefined,
          effort:takeoverModal.effort.trim() || undefined, extra:takeoverModal.extra.trim() || undefined,
        }, scope);
        refreshActiveConversation();
      } else {
        const updated = await invoke<AppSnapshot>("takeover_paused_task", {
          sessionId: takeoverModal.task.session_id,
          taskId: takeoverModal.task.task_id,
          target: takeoverModal.task.target,
          agent: takeoverModal.agent,
          modelOverride: takeoverModal.model.trim() || null,
          effortOverride: takeoverModal.effort.trim() || null,
          extraInstruction: takeoverModal.extra.trim() || null,
        });
        setSnapshot(updated);
      }
      closeTakeoverModal();
      setTakeoverFeedback("已提交接手请求，请在本对话查看执行进度。");
    } catch (err) {
      setSendError(`接手失败，请核对任务状态和接手配置。\n${String(err)}`);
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

  const [pollerState, ...pollerDetails] = (snapshot?.poller_status ?? "加载中...").split("\n");
  const pollerHealthy = snapshot?.last_poll_at && !/失败|未配置|异常/.test(pollerState);

  const renderSessionItem = (sess: Session) => {
    const unread = alerts.unread.filter(t => t.session === sess.id).length;
    const hasPendingApproval = liveRuns.some(r => r.session_id === sess.id && r.pending_approval);
    const project = matches && sess.project_id && projectById[sess.project_id];
    const members = sessionAgents(sess).map(agentDisplayName).join("、");
    return (
      <div key={sess.id} className="ag-session-item">
        <button className="ag-session-open" type="button" onClick={() => handleSelectSession(sess.id)}
          title={members ? sess.title + " · " + members : sess.title}
          aria-current={!showSettings && activeSessionId === sess.id ? "true" : undefined}>
          {project && <small>{project.name}</small>}
          <span className="ag-session-line">
            <span className="ag-session-title">{sess.title}</span>
            <time className="ag-session-time">{formatShortTime(sess.updated_at)}</time>
          </span>
          <span className="ag-session-meta">
            {unread > 0 && <span>{unread} 未读</span>}
            {hasPendingApproval ? <span>待批准</span> : sess.running_count > 0 && (
              <span className="ag-running-tag"><span className="ag-running-dot" />
                运行中{sess.running_count > 1 && ` (${sess.running_count})`}
              </span>
            )}
            {sess.review_status && <span>{sess.review_status.replace(/^已完成（审查(.+)）$/, "审查 $1")}</span>}
            {!!sess.queued_count && <span>排队中 ({sess.queued_count})</span>}
            {pausedSessionIds.has(sess.id) && <span>{pausedSessionIds.get(sess.id)}</span>}
          </span>
        </button>
        <div className="ag-session-item-actions">
          <button type="button" title="更改所属项目" aria-label={"更改所属项目 " + sess.title}
            onClick={() => setMoveSessionModal(sess)}><Icon name="folder" size={16} /></button>
          <button type="button" title="删除会话" aria-label={"删除会话 " + sess.title}
            onClick={() => setConfirmDeleteSession(sess)}><Trash2 size={16} aria-hidden /></button>
        </div>
      </div>
    );
  };

  const historyRows = useMemo(() => showSettings ? null : messages.map((msg) => {
      const name = memberNames[msg.sender];
      if (msg.is_status && !msg.turn_meta && !msg.process_events?.length && msg.process_duration_secs == null) {
        return (
          <div key={msg.id} data-alert-message={msg.id} className="ag-status-line">
            <span className="ag-status-badge"><MemberDot sender={msg.sender} />{name}</span>
            <span className="ag-status-content">{messageText(msg)}</span>
            <span className="ag-status-time">
              {formatShortTime(msg.timestamp)}
            </span>
          </div>
        );
      }

      const isMe = msg.sender === "Me";
      const meta = msg.turn_meta;
      const model = replyModel(meta,msg.sender);
      const atts = msg.attachments ?? [];
      const imgAtts = atts.filter((a) => a.is_image);
      const fileAtts = atts.filter((a) => !a.is_image);
      const hiddenImageKeys = collectHiddenImageKeys(atts);
      const displayContent = formatDisplayMessageContent(messageText(msg), hiddenImageKeys);

      return (
        <div
          key={msg.id}
          data-alert-message={msg.id}
          className={`ag-msg-row ${isMe ? "ag-msg-row-me" : ""}`}
        >
          <Avatar sender={msg.sender}/>
          <div className={isMe ? "ag-msg-col ag-msg-col-me" : "ag-msg-col"}>
            {(model || msg.is_queued) && <div className="ag-msg-head">
              {model && <span className="ag-msg-sender">{model}</span>}
              {msg.is_queued && <span className="ag-queued-pill">排队中</span>}
            </div>}
            <ProcessTimeline events={msg.process_events?.filter(knownProcessEvent) ?? []}
              scope={[activeSessionId,msg.task_id,msg.sender,meta?.step,msg.process_events?.[0]?.timestamp,msg.process_events?.[0]?.id ?? msg.id].join(":")}
              status={meta?.status} duration={msg.process_duration_secs} />
            {meta && <TurnDetails meta={meta} />}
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
                    <FileText size={18} aria-hidden />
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

          </div>
        </div>
      );
    }), [showSettings, messages, imageUrls, handleOpenFile, canOpenFiles, activeSessionId]);

  const takeoverCap = capabilities.find((c) => c.agent === takeoverModal?.agent);
  const takeoverModels = takeoverLiveModels(takeoverCap);
  const pausedStep = takeoverModal?.paused.task.steps[takeoverModal.paused.failed_step_pos];
  const originalModel = pausedStep?.agent === takeoverModal?.agent ? pausedStep?.model?.trim() ?? "" : "";
  const takeoverDefaultModel = takeoverModal
    ? takeoverDefault(takeoverModal.paused, takeoverModal.agent, loadedSelections)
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

  const draftAdmission = isDraftNew && (
    <div className="ag-draft-agents">
      <span className="ag-draft-agents-label">会话准入</span>
      {(phone ? phoneAgents : ALL_AGENTS).map((agent) => {
        const checked = draftAllowed.includes(agent);
        return (
          <button key={agent} type="button" aria-pressed={checked}
            className={`ag-agent-toggle ${checked ? "ag-agent-toggle-on" : ""}`}
            onClick={() => handleToggleDraftAgent(agent)}>
            {checked && <Check size={14} aria-hidden />}{agentDisplayName(agent)}
          </button>
        );
      })}
    </div>
  );
  const drawerSessions = matches ?? sessions;
  const renderPhoneSessionItem = (sess: Session, showProjectTag = false) => {
    const unreadCount = alerts.unread.filter((t) => t.session === sess.id).length;
    const hasPendingApproval = liveRuns.some(
      (r) => r.session_id === sess.id && Boolean(r.pending_approval)
    );
    const projectName = sess.project_id ? projectById[sess.project_id]?.name : undefined;
    return (
      <div
        key={sess.id}
        className="phone-chat-row"
        aria-current={sess.id===activeSessionId ? "true" : undefined}
        onClick={() => handleSelectSession(sess.id)}
        role="button"
        tabIndex={0}
        onKeyDown={(e) => {
          if (e.target===e.currentTarget && (e.key === "Enter" || e.key === " ")) {
            e.preventDefault();
            handleSelectSession(sess.id);
          }
        }}
      >
        <div className="phone-chat-row-main">
          {showProjectTag && projectName && (
            <div className="phone-chat-row-proj">{projectName}</div>
          )}
          <div className="phone-chat-row-top">
            <span className="phone-chat-row-title">{sess.title}</span>
            <span className="phone-chat-row-time">{formatShortTime(sess.updated_at)}</span>
          </div>
          <div className="phone-chat-row-meta">
            {unreadCount > 0 && <span className="phone-pill phone-pill-unread">{unreadCount} 未读</span>}
            {hasPendingApproval ? (
              <span className="phone-pill phone-pill-warn">待批准</span>
            ) : (
              sess.running_count > 0 && (
                <span className="phone-pill phone-pill-live">
                  <span className="ag-running-dot" />
                  运行中{sess.running_count > 1 ? ` · ${sess.running_count}` : ""}
                </span>
              )
            )}
            {sess.review_status && <span className="phone-pill">{sess.review_status.replace(/^已完成（审查(.+)）$/, "审查 $1")}</span>}
            {(sess.queued_count ?? 0) > 0 && (
              <span className="phone-pill">排队中 ({sess.queued_count})</span>
            )}
            {pausedSessionIds.has(sess.id) && (
              <span className="phone-pill phone-pill-warn">{pausedSessionIds.get(sess.id)}</span>
            )}
          </div>
        </div>
        {phone?.tasks && (
          <button
            type="button"
            className="phone-chat-more"
            aria-label={"管理对话 " + sess.title}
            onClick={(e) => {
              e.stopPropagation();
              setSessionMenu(sess);
            }}
          >
            <Icon name="more" />
          </button>
        )}
      </div>
    );
  };

  const projectList = <>
    {projectError && <div className="ag-project-err">{projectError}</div>}
    {!projects.length && <div className="ag-projects-empty">尚未添加项目文件夹</div>}
    {projects.map(project => {
      const expanded = !(collapsedProjects[project.id] ?? !!phone);
      const items = sessionsByProject[project.id] ?? [];
      const actions = <>
        <button type="button" aria-label={"在 " + project.name + " 新建对话"} title="新建对话" onClick={() => {
          setCollapsedProjects(prev => ({...prev, [project.id]: false}));
          handleStartNewDraft(project.id);
        }}><Icon name="add" size={16} />{!phone && "新建对话"}</button>
        <button type="button" aria-label={"重命名 " + project.name} title="重命名项目"
          onClick={() => { setPanel(null); setRenameProjectModal({project, name: project.name}); }}>
          <Pencil size={16} aria-hidden />{!phone && "重命名项目"}
        </button>
        <button type="button" aria-label={"移除 " + project.name} title="从列表移除项目（不删除磁盘文件）"
          onClick={() => { setPanel(null); setConfirmDeleteProject(project); }}>
          <Icon name="close" size={16} />{!phone && "移除项目"}
        </button>
      </>;
      return <div key={project.id} className="ag-project-group">
        <Collapsible className="ag-project-section" open={expanded}
          onOpenChange={open => setCollapsedProjects(prev => ({ ...prev, [project.id]: !open }))}
          trigger={<span className="ag-project-row" title={project.path}>
            <Icon name="folder" size={16} /><span>{project.name}</span><small>{items.length}</small>
          </span>}>
          <ProjectSessions sessions={items} renderItem={phone ? session => renderPhoneSessionItem(session) : renderSessionItem} />
        </Collapsible>
        {(!phone || phone.tasks) && <div className="ag-project-actions">
          {phone ? actions : (
            <Popover label={project.name + " 项目操作"} trigger={<Icon name="more" size={16} />}
              {...panelProps(`project-${project.id}`)}>
              <div className="ag-choice-list">{actions}</div>
            </Popover>
          )}
        </div>}
      </div>;
    })}
  </>;

  const activeHeader = activeSession && (
    <div className="ag-active-header">
      <h1 className="ag-topbar-title" title={activeSession.title}>{activeSession.title}</h1>
      <div className="ag-header-badges">
        {effectiveAllowedAgents.map(agent => (
          <span key={agent}><MemberDot sender={agent} />{agentDisplayName(agent)}</span>
        ))}
        {activeSession.running_count > 0 && <span className="ag-running-tag">
          <span className="ag-running-dot" />运行中{activeSession.running_count > 1 && ` (${activeSession.running_count})`}
        </span>}
        {!!activeSession.queued_count && <span>排队中 ({activeSession.queued_count})</span>}
      </div>
    </div>
  );
  const sendOptions = <div className="ag-send-options">
    {(!phone || phone.canAct("message")) && <label>
      仅记录，不派发
      <Switch label="仅记录，不派发" checked={selectedAgent === null}
        disabled={!phone && !effectiveAllowedAgents.length}
        onCheckedChange={checked => { setChatMode(null); setSelectedAgent(checked ? null : "Auto"); }} />
    </label>}
    {draftAdmission}
    {chatOptions && selectedAgent && !multiMode && !activeLoop && <MessageModels
      agents={selectedAgent === "Auto" ? effectiveAllowedAgents : [selectedAgent]}
      capabilities={capabilities} defaults={loadedSelections} overrides={overrides} change={setOverrides}
      loading={loadingCaps} error={modelSaveError} reload={() => void loadModelSettings(true)} />}
  </div>;

  const modeItems: PickerItem<ComposerMode>[] = [];
  if (chatMode && !multiMode) modeItems.push({value: "unavailable", label: "请重新选择方式", disabled: true});
  if (selectedAgent === null) modeItems.push({value: "", label: "仅记录", disabled: true});
  modeItems.push({value: "Auto", label: "单次 · 自动"}, ...participants.map(value => ({value, label: agentDisplayName(value)})));
  if (collab) modeItems.push({value: "Collab", label: "协作 · 先做再审"});
  if (chatOptions && participants.length === 2) {
    modeItems.push({value: "Parallel", label: "并行 · 同时做"});
  }
  if (loopMode) modeItems.push({value: "Loop", label: "循环 · 执行与审查"});
  if (customSteps && participants.length) modeItems.push({value:"Custom", label:"自定义 · 自己排步骤"});

  return (
    <div {...swipe} className={phone?"ag-shell phone-workspace"+(!phone.tasks?" view-only":"")+(sidebar?" show-projects":"")+(phoneInChat?" phone-in-chat":""):"ag-shell"}>
      {phone && <PhoneBar phone={phone} settings={showSettings} expanded={options}
        title={isDraftNew ? "新对话" : activeSession?.title || "Harness"}
        menu={openDrawer}
        toggle={()=>showSettings ? handleToggleSettings() : phone.ready && (phone.canControl || activeSession) ? setPanel(options ? null : "options") : phone.open("connection")}
        create={()=>handleStartNewDraft()} />}
      {phone?.offline && (
        <div className="phone-conn-wrap">
          <button type="button" className="phone-conn-pill" onClick={()=>{setShowSettings(false);setPanel(null);phone.open("connection")}}>
            <span className="phone-conn-dot" aria-hidden="true" />
            <span>{phone.status}</span>
          </button>
        </div>
      )}
      {phone && sidebar && <button className="phone-shade" aria-label="收起菜单" onClick={()=>setSidebar(false)} />}
      {/* Projects and conversations */}
      {(!phone || sidebar)&&<aside className="ag-sidebar" aria-label={phone?"侧边栏":undefined}>
        <div className="ag-sidebar-top">
          <div className="ag-brand">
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
            <Icon name="add" />
            <span>新建对话</span>
          </button>}
        </div>

        <div className="ag-sidebar-scroll">
          {missingAlert && <p role="status" className="ag-missing-alert">{missingAlert}</p>}
          {(!phone || phone.ready) && <div className="ag-search">
            <Icon name="search" size={16} />
            <input type="search" aria-label="搜索对话" placeholder="搜索对话或项目"
              value={search} onChange={e => setSearch(e.target.value)} />
            {search && <button type="button" aria-label="清空搜索" onClick={() => setSearch("")}><Icon name="close" size={16} /></button>}
          </div>}
          {phone ? (
            phone.ready && <>
              {!matches && (projects.length > 0 || phone.tasks) && (
                <Collapsible className="phone-projects" trigger="项目">
                  {phone.tasks && <button type="button" className="ag-section-add-btn" onClick={() => void handlePickProjectFolder()}>
                    <Icon name="add" size={16} />添加项目
                  </button>}
                  {projectList}
                </Collapsible>
              )}
              <section className="phone-list-section">
                <div className="phone-list-head">{matches ? "搜索结果" : "最近对话"}</div>
                {!snapshot ? <div className="phone-list-empty">正在同步对话…</div>
                  : !drawerSessions.length ? <div className="phone-list-empty">{matches ? "没有匹配的对话" : "暂无历史对话"}</div>
                  : drawerSessions.slice(0, visibleUncategorizedCount).map(sess=>renderPhoneSessionItem(sess,true))}
                {visibleUncategorizedCount < drawerSessions.length && <button type="button" className="phone-load-more"
                  onClick={()=>setVisibleUncategorizedCount(n=>n+10)}>展开更多对话</button>}
              </section>
            </>
          ) : <>
          {matches ? <div className="ag-sidebar-section">
            {matches.length ? matches.map(sess => renderSessionItem(sess)) : "没有匹配的对话"}
          </div> : <>
          <div className="ag-sidebar-section">
            <div className="ag-section-head">
              <span>项目</span>
              <button type="button" className="ag-section-add-btn" title="添加本地文件夹为项目"
                onClick={() => void handlePickProjectFolder()}><Icon name="add" size={16} />添加</button>
            </div>
            {projectList}
          </div>

          {/* Uncategorized Conversations Section */}
          <div className="ag-sidebar-section">
            <div className="ag-section-head">
              <span>对话</span>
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
                uncategorizedSessions.slice(0, visibleUncategorizedCount).map((sess) => renderSessionItem(sess))
              )}
            </div>
          </div>
          </>}
          </>}
        </div>

        {phone ? <PhoneLinks phone={phone} close={()=>setSidebar(false)} settings={showSettings} toggleSettings={handleToggleSettings}/>
        : <div className="ag-sidebar-footer">
          <div
            className="ag-poller-pill"
            title={
              snapshot
                ? `${snapshot.poller_status}${
                    snapshot.last_poll_at ? `\n上次检查 ${snapshot.last_poll_at}` : ""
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
              <span>{pollerState}</span>
              <span>上次检查 {snapshot?.last_poll_at?.slice(-8) ?? "暂无"}</span>
              {pollerDetails.map((line, i) => <span key={i}>{line}</span>)}
            </span>
          </div>
          <button
            type="button"
            className={`ag-footer-settings-btn ${
              showSettings ? "ag-footer-settings-btn-active" : ""
            }`}
            hidden={!!phone} onClick={handleToggleSettings}
          >
            <Icon name={showSettings ? "chat" : "settings"} size={16} />{showSettings ? "返回对话" : "设置"}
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
        {phone?.canDispatch && !phone.workspace && editingSteps && <>
          <button type="button" className="phone-shade options-shade" aria-label="收起发送到旧版电脑" onClick={closeSteps}/>
          <section className="ag-topbar phone-steps" role="dialog" aria-label="发送到旧版电脑">
            <div className="phone-sheet-title">
              <strong>发送到旧版电脑</strong>
              <button type="button" aria-label="关闭发送到旧版电脑" onClick={closeSteps}><Icon name="close"/></button>
            </div>
            {phone.offline && <p role="status">{phone.status}</p>}
            <Control dispatch canLeave={stepControlCanLeave} support={phone} instance={phone.instanceId || ""}
              scope={phone.receiptScope} enabled={!phone.offline && !phone.paused} detailId={activeSessionId || ""}
              draft={{
                project:(isDraftNew ? draftProjectId : activeSession?.project_id) || "",
                session:activeSessionId || "", allowed:effectiveAllowedAgents.filter(a=>phoneAgents.includes(a)),
                title:"",
                requirements:inputText,
                attachments:pendingFiles.map(({file_name,mime_type,data_base64})=>({file_name,mime_type,data_base64})),
                submitted:()=>{
                  editDraft(d=>({...d,text:d.text===inputText?"":d.text,files:phone.uploads ? d.files.filter(f=>!pendingFiles.includes(f)) : d.files}));
                },
              }}
              open={(id,meta)=>{setEditingSteps(false);phone.dispatched({id,...meta})}}
              refresh={()=>setBatchRefresh(n=>n+1)} disconnect={phone.onControlDisconnect || (()=>{})}/>
          </section>
        </>}
        {phone ? (
          <Sheet title="对话选项" {...panelProps("options")}>
            {phone.canControl && !phone.tasks && <GrantHelp phone={phone} close={() => setPanel(null)} />}
            {phone.tasks && sendOptions}
            {activeSession && <>
              {activeHeader}
              <div className="ag-choice-list">
                <button type="button" onClick={() => openLogs()}>查看原始日志</button>
                {phone.tasks && <button type="button" className="ag-destructive" onClick={() => {
                  setPanel(null);
                  setConfirmDeleteSession(activeSession);
                }}>删除此对话</button>}
              </div>
            </>}
          </Sheet>
        ) : (
          <header className="ag-topbar">
            {showSettings || isDraftNew || !activeSession
              ? <h1 className="ag-topbar-title">{showSettings ? "设置" : isDraftNew ? "新对话" : "Harness"}</h1>
              : <>
                {activeHeader}
                <Popover label="对话操作" trigger={<Icon name="more" />} {...panelProps("history")}>
                  <div className="ag-choice-list">
                    <button type="button" onClick={() => openLogs()}>查看原始日志</button>
                  </div>
                </Popover>
              </>}
            <button type="button" className="ag-top-settings" aria-label={showSettings ? "收起设置" : "设置"}
              title={showSettings ? "收起设置" : "设置"} onClick={handleToggleSettings}>
              <Icon name={showSettings ? "close" : "settings"} />
            </button>
          </header>
        )}

        {/* Settings Panel */}
        {showSettings ? (
          <div className="ag-settings-page settings-page">
            <div className="settings-content">
              <section className="settings-section settings-head">
                <h2>应用更新</h2>
                <div className="settings-actions">
                  <button type="button" className="ag-btn-primary" disabled={updateBusy}
                    onClick={() => void checkForUpdates()}>
                    {updateBusy ? "更新处理中…" : "检查更新"}
                  </button>
                  <span role="status" aria-live="polite">{updateMessage}</span>
                </div>
              </section>
              <form className="settings-section" onSubmit={handleSaveSettings}>
                <h2>基础设置</h2>
                {phone&&<p>已保存的密码和密钥以圆点显示。保留圆点可沿用原值，输入新值可替换，清空可删除。</p>}
                <label className="settings-switch">任务系统通知和未读角标
                  <Switch label="任务系统通知和未读角标" checked={phone ? phone.alerts : alerts.enabled}
                    onCheckedChange={checked => phone ? phone.notify(checked) : alerts.toggle(checked)} />
                </label>
                {/* Keep the email fields mounted for native form validation when folded. */}
                <details className="settings-mail"><summary>邮箱自动化（可选）</summary>
                <div className="settings-field">
                  <label htmlFor="gmail-account">Gmail 账号</label>
                  <input
                    id="gmail-account"
                    type="email"
                    value={gmailAccount}
                    onChange={(e) => { markEdited("gmail_account"); setGmailAccount(e.target.value); }}
                    placeholder="you@gmail.com"
                  />
                </div>
                <div className="settings-field">
                  <label htmlFor="done-recipients">DONE 收件人</label>
                  <input id="done-recipients" value={doneRecipients ?? ""}
                    onChange={e => { markEdited("done_recipients"); setDoneRecipients(e.target.value); }}
                    placeholder="多个邮箱用逗号分隔，留空按原邮件回复" />
                </div>
                <div className="settings-field">
                  <label htmlFor="gmail-pw">Gmail 应用专用密码</label>
                  <input
                    id="gmail-pw"
                    type="password"
                    value={gmailPassword}
                    onChange={(e) => { markEdited("gmail_app_password"); setGmailPassword(e.target.value); }}
                    placeholder="16 位应用专用密码"
                  />
                </div>
                <div className="settings-field">
                  <label htmlFor="ds-key">DeepSeek API key</label>
                  <input
                    id="ds-key"
                    type="password"
                    value={deepseekKey}
                    onChange={(e) => { markEdited("deepseek_api_key"); setDeepseekKey(e.target.value); }}
                    placeholder="sk-..."
                  />
                </div>
                <div className="settings-field">
                  <label htmlFor="poll-interval">轮询间隔（秒）</label>
                  <input
                    id="poll-interval"
                    type="number"
                    min={5}
                    value={pollInterval}
                    onChange={(e) => { markEdited("poll_interval_secs"); setPollInterval(Number(e.target.value)); }}
                  />
                </div>
                </details>
                <div className="settings-field">
                  <label htmlFor="ctx-max-msgs">共享上下文消息条数上限（默认 100）</label>
                  <input
                    id="ctx-max-msgs"
                    type="number"
                    min={10}
                    max={1000}
                    value={contextMaxMessages}
                    onChange={(e) => { markEdited("context_max_messages"); setContextMaxMessages(Number(e.target.value)); }}
                  />
                </div>
                <div className="settings-field">
                  <label htmlFor="ctx-max-kb">共享上下文大小上限（KB，默认 200，最高 300）</label>
                  <input
                    id="ctx-max-kb"
                    type="number"
                    min={16}
                    max={300}
                    value={contextMaxKb}
                    onChange={(e) => { markEdited("context_max_kb"); setContextMaxKb(Number(e.target.value)); }}
                  />
                </div>
                <div className="settings-field">
                  <label htmlFor="ctx-quota-pct">模型上下文配额比例（%，默认 50，范围 5–90）</label>
                  <input
                    id="ctx-quota-pct"
                    type="number"
                    min={5}
                    max={90}
                    value={contextQuotaPercent}
                    onChange={(e) => { markEdited("context_quota_percent"); setContextQuotaPercent(Number(e.target.value)); }}
                  />
                </div>
                <div className="settings-actions">
                  <button type="submit" className="ag-btn-primary">
                    保存基础设置
                  </button>
                  {saveMessage && <span className="save-msg">{saveMessage}</span>}
                </div>
              </form>

              <MobileAccessSettings remoteInvoke={phone?.invoke} canPair={phone?.tasks}/>
              <CodexAccountsSettings remoteInvoke={phone?.invoke}/>

              <section className="settings-section">
                <h2>执行权限（全局）</h2>
                <button type="button" className="permission-choice" aria-pressed={permissionMode === "FullControl"}
                  onClick={() => handleSelectPermissionMode("FullControl")}>
                  <strong>完全控制（默认）</strong>
                  <span>Agent 直接执行文件读写与终端命令，不中途停下来询问。</span>
                  {permissionMode === "FullControl" && <Check size={18} aria-hidden />}
                </button>
                <button type="button" className="permission-choice" aria-pressed={permissionMode === "AskApproval"}
                  onClick={() => handleSelectPermissionMode("AskApproval")}>
                  <strong>请求申请</strong>
                  <span>Agent 执行写文件、跑命令等敏感操作前会在聊天流里弹出批准/拒绝按钮，等你决定后再继续；拒绝则跳过该操作。</span>
                  {permissionMode === "AskApproval" && <Check size={18} aria-hidden />}
                </button>
                <div className="permission-note">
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
              </section>

              <form className="settings-section" onSubmit={handleSaveModels}>
                <div className="settings-head">
                  <h2>
                    模型配置（模型 + 推理强度）
                    {loadingCaps && (
                      <span className="model-loading">
                        （正在查询各工具支持的模型与档位...）
                      </span>
                    )}
                  </h2>
                  {rolesFilePath && (
                    <span className="roles-path" title={rolesFilePath}>
                      数据源：{rolesFilePath}
                    </span>
                  )}
                </div>

                <div className="settings-models">
                  {capabilities.filter(cap=>ALL_AGENTS.includes(cap.agent)).map((cap) => {
                    const sel = selectionsDraft[cap.name];
                    const modelVal = sel?.model ?? "";
                    return (
                      <div key={cap.name} className="settings-model">
                        <div className="model-pair">
                          <span className="settings-agent">{cap.name}</span>
                          <div className="model-field">
                            <label className="slot-label">
                              模型（共 {cap.models.length} 个可用）
                            </label>
                            <ModelPicker label={cap.name + " 模型"} models={cap.models} model={modelVal}
                              effort={sel?.effort} efforts={m => settingsEfforts(cap,m)} required custom
                              onChange={(model,effort) => {
                                markModelEdited();
                                setSelectionsDraft(prev => ({
                                ...prev, [cap.name]:{...prev[cap.name], model,
                                  effort:effort || prev[cap.name]?.effort || "high",
                                  available_efforts:settingsEfforts(cap,model)}
                                }));
                              }}/>
                          </div>
                        </div>

                        <Collapsible className="settings-roles" trigger="协作时的默认模型和推理强度">
                          {(["execute","review"] as const).map(role=><RolePicker key={role} role={role}
                            setting agents={[cap.agent]} defaults={selectionsDraft} capabilities={capabilities}
                            choice={{agent:cap.agent,...sel?.role_defaults?.[role]}}
                            change={({model, effort})=>{
                              markModelEdited();
                              setSelectionsDraft(prev=>({...prev,
                                [cap.name]:{...prev[cap.name],role_defaults:{...prev[cap.name]?.role_defaults,[role]:{model,effort}}}
                              }));
                            }}/>)}
                        </Collapsible>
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
                    <label className="settings-switch">
                      <Switch label="路由模型" checked={semanticRouterDraft.enabled}
                        onCheckedChange={enabled => { markModelEdited(); setSemanticRouterDraft(prev => ({ ...prev, enabled })); }} />
                      <span>
                        {semanticRouterDraft.enabled
                          ? "已开启（自动模式下由路由模型判断派发对象）"
                          : "已关闭（仅使用规则匹配）"}
                      </span>
                    </label>
                  </div>

                  <div className="router-config-head">
                    <span className="router-config-title">执行监督（Watchdog）</span>
                    <label className="settings-switch">
                      <Switch label="执行监督" checked={watchdogEnabledDraft} onCheckedChange={enabled => { markModelEdited(); setWatchdogEnabledDraft(enabled); }} />
                      <span>
                        {watchdogEnabledDraft
                          ? "已开启（每 30 分钟巡检循环，10 分钟静默先判断再延长，360 分钟兜底）"
                          : "已关闭（10 分钟无输出直接超时，360 分钟兜底）"}
                      </span>
                    </label>
                  </div>

                  <div className="router-config-head">
                    <span className="router-config-title">邮件语义理解（Gemini 订阅）</span>
                    <label className="settings-switch">
                      <Switch label="邮件语义理解" checked={llmParserFallbackDraft} onCheckedChange={enabled => { markModelEdited(); setLlmParserFallbackDraft(enabled); }} />
                      <span>
                        {llmParserFallbackDraft
                          ? "明写协议在本地解析。其余来信仅用 Gemini 订阅理解，额度耗尽时暂停。"
                          : "只在本地解析明写协议。暂留的自由文本需在开启后回复续办或重发。" }
                      </span>
                    </label>
                  </div>

                  {(() => {
                    const routerCap =
                      capabilities.find(
                        (c) => c.name === semanticRouterDraft.agent
                      );
                    const modelsList = routerCap?.models ?? (semanticRouterDraft.agent==="DeepSeek" ? ["deepseek-v4-pro", "deepseek-flash"] : []);
                    const srModelVal = semanticRouterDraft.model;
                    return (
                      <div className="settings-model router-model-row">
                        <div className="model-pair">
                          <div className="effort-field">
                            <label className="slot-label">路由 Agent</label>
                            <SettingsSelect mobile={!!phone} label="路由 Agent" value={semanticRouterDraft.agent}
                              onChange={handleRouterAgentChange} items={[
                                { value: "DeepSeek", label: "DeepSeek（仅路由）" },
                                { value: "Gemini", label: "Gemini" },
                                { value: "GPT", label: "GPT" },
                              ]} />
                          </div>
                          <div className="model-field">
                            <label className="slot-label">
                              路由模型（共 {modelsList.length} 个可用）
                            </label>
                            <ModelPicker label="路由模型" models={modelsList} model={srModelVal} custom
                              onChange={model => { markModelEdited(); setSemanticRouterDraft(prev => ({...prev,model})); }}/>
                          </div>
                        </div>
                      </div>
                    );
                  })()}
                </div>

                <div className="settings-actions">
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
            <main ref={streamRef} className="ag-stream" onScroll={phone ? e => {
              const {scrollHeight, scrollTop, clientHeight} = e.currentTarget;
              const isReading = scrollHeight - scrollTop - clientHeight > 64;
              setReadingHistory(isReading);
              if (!isDraftNew && activeSessionId) {
                scrollPositionsRef.current.set(activeSessionId, {
                  top: scrollTop,
                  readingHistory: isReading,
                });
              }
            } : undefined} onClick={() => {
              if (!activeJump && historyId && alerts.unread.length) alerts.readSession(historyId);
            }}>
              <div className="ag-stream-inner">
                {phone && (isDraftNew || !phone.ready) ? (
                  <div className="phone-welcome">
                    {phone.ready && phone.chatAttachments && <p>可以添加图片和文件</p>}
                    {!phone.ready && <h1>新对话</h1>}
                    {!phone.ready && phone.notice && <p role="status">{phone.notice}</p>}
                    {!phone.composer && phone.canDispatch && (sendError || chatMode==="Custom" || chatMode==="Loop" || chatMode==="Collab") &&
                      <div role="alert">
                        <p>{sendError || legacyHint}</p>
                        {!phone.uploads && <p>附件只留在本机草稿中，不会随本次发送上传。</p>}
                        <div style={{display:"grid", gap:"var(--space-2)", marginBlock:"var(--space-3)"}}>
                          <button type="button" onClick={() => setSendError(keptDraftHint)}>保留原草稿</button>
                          <button type="button" disabled={sending} onClick={() => {
                            setChatMode(null);
                            setSendError(null);
                            openSteps(null);
                          }}>改为旧版兼容派发（保留正文与附件）</button>
                        </div>
                      </div>}
                    {!phone.ready && <button disabled={phone.canDispatch && sending} onClick={()=>phone.canDispatch ? openSteps() : phone.open("connection")}>
                      {phone.canDispatch ? "发送到旧版电脑" : "连接桌面端"}</button>}
                  </div>
                ) : isDraftNew ? (
                  <div className="ag-welcome">
                    <h2>开始一段新对话</h2>
                    <p>可直接拖入或粘贴图片和文件</p>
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
                    <TurnStream loop={activeLoop} messages={messages} history={historyRows ?? []} mobile={!!phone}
                      selectedBranches={selectedBranches}
                      selectBranch={(group, step) => setSelectedBranches(prev => prev[group] === step ? prev : {...prev, [group]:step})}
                      runs={activeLiveRuns} jump={verifiedJump} live={activeLiveRuns.map((run) => {
                      if (!Object.prototype.hasOwnProperty.call(memberNames,run.agent)) return null;
                      const model = modelLabel(run.model, run.effort);
                      const events = run.events?.filter(knownProcessEvent) ?? [];
                      const pending = run.pending_approval;
                      return (
                        <div key={run.run_id} className="ag-msg-row ag-live-run-wrap">
                          <Avatar sender={run.agent}/>
                          <div className="ag-live-card">
                            <div className="ag-live-head">
                              <div className="ag-live-head-left">
                                <span className="ag-msg-sender">{model}</span>
                                {pending && <span>等待你的批准</span>}
                              </div>
                              {run.turn_meta?.mode!=="Loop" && (!phone || phone.tasks && phone.canAct("pause") && (run.target || phone.livePause)) &&
                                <button type="button" disabled={interrupting}
                                  onClick={()=>void pauseLive(run)}>暂停</button>}
                              {run.turn_meta?.mode!=="Loop" && canInterrupt && <button type="button" disabled={interrupting}
                                onClick={()=>selectStop(run)}>停止</button>}
                            </div>
                            <ProcessTimeline events={events} running duration={run.elapsed_secs}
                              scope={[activeSessionId,run.task_id,run.agent,run.step_index,events[0]?.timestamp,events[0]?.id ?? run.run_id].join(":")}/>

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
                    })}/>
                    {activeLoop && !activeLoop.queued && !activeLoop.phase.startsWith("Paused") &&
                      <div className="ag-loop-controls">
                        <strong>循环 · 第 {activeLoop.current_round} / {activeLoop.max_rounds} 轮</strong>
                        {loopMode && loopActions(activeLoop).map(([kind,text])=>
                          <button key={kind} disabled={sending || phone?.offline} onClick={()=>void sendLoopAction(kind)}>{text}</button>)}
                      </div>}
                    {activeQueuedBatches.map((item) => (
                      <div key={item.id} className="phone-queued-card">
                        <div className="phone-queued-head">
                          <div className="phone-queued-title">
                            <span className="phone-pill">排队</span>
                            <strong>{batchName(item)}</strong>
                          </div>
                          <div className="phone-queued-actions">
                            {(!phone || phone.tasks) && item.actions?.includes("pause") && (
                              <button
                                type="button"
                                className="phone-queued-btn"
                                onClick={() => void pauseQueue(item)}
                              >
                                暂停排队
                              </button>
                            )}
                            {item.batch && (
                              <button
                                type="button"
                                className="phone-queued-btn"
                                onClick={() => openLogs(item.batch)}
                              >
                                查看日志
                              </button>
                            )}
                          </div>
                        </div>
                        {item.note && <div className="phone-queued-note">{systemText(item.note,item.task)}</div>}
                      </div>
                    ))}
                    {/* Paused Tasks awaiting Takeover */}
                    {activePausedTasks.map((task) => {
                      const paused = task.paused_state;
                      if (!paused) return null;
                      const wait = paused.quota_wait;
                      const failedStep = paused.task.steps[paused.failed_step_pos];
                      if (paused.task.mode==="Loop" && activeLoop?.target.batch===task.target.batch) {
                        const decision = activeLoop.phase==="PausedUnclearVerdict" || activeLoop.phase==="PausedPendingNextRound";
                        return <div key={task.task_id} className="ag-paused-card" data-alert-paused={task.task_id}
                          data-alert-batch={task.target.batch} data-alert-revision={task.target.revision} data-alert-step={task.target.step}>
                          <div className="ag-loop-controls">
                            <strong>第 {activeLoop.current_round} / {activeLoop.max_rounds} 轮 · {failedStep?.role==="review"?"审查":"执行"}</strong>
                            {agentDisplayName(paused.failed_agent)} · {failedStep?.model || "默认模型"}
                          </div>
                          <p className="ag-paused-reason">{wait ? quotaWaitDetail(wait) : systemText(paused.failure_reason,task.task_id)}</p>
                          {loopMode && <div className="ag-loop-controls">
                            {wait && <button disabled={sending || phone?.offline} onClick={()=>void stopQuotaRecovery(task,false)}>停止等待</button>}
                            {loopActions(activeLoop).map(([kind,text])=>
                              <button key={kind} disabled={sending || phone?.offline} onClick={()=>void sendLoopAction(kind)}>{text}</button>)}
                            {!decision && canTakeover && <button disabled={sending || phone?.offline} onClick={()=>handleOpenTakeoverModal(task)}>换模型接手</button>}
                          </div>}
                        </div>;
                      }
                      const remainingSteps = remainingPausedSteps(paused);
                      const pending = currentBatches.find(b => b.id === task.target?.batch &&
                        b.revision === task.target?.revision && b.original?.pending && b.actions?.includes("resume"));
                      return (
                        <div key={task.task_id} data-alert-paused={task.task_id} data-alert-batch={task.target?.batch} data-alert-revision={task.target?.revision} data-alert-step={task.target?.step} className="ag-paused-card">
                          <div className="ag-paused-head">
                            <div className="ag-paused-head-left">
                              <span className="ag-paused-pill">{quotaWaitLabel(wait)}</span>
                              <span className="ag-paused-title">
                                {displayTitle(paused.task.description || activeSession?.title, task.task_id)} · {" "}
                                {paused.task.mode === "Collab" ? failedStep?.role === "review" ? "审查" : "执行" :
                                  paused.task.mode === "Parallel" && failedStep?.role ? "并行" :
                                  "步骤 " + (failedStep?.index ?? paused.failed_step_pos + 1)}（
                                {agentDisplayName(paused.failed_agent)}）{wait ? "额度耗尽" : "已暂停"}
                              </span>
                            </div>
                            {wait && (!phone || phone.tasks && phone.canAct("pause")) && (
                              <div className="ag-quota-actions">
                                <button type="button" onClick={() => stopQuotaRecovery(task, false)}>停止等待</button>
                                <AlertDialog trigger="取消任务" title="取消这项任务？" description="取消后将无法继续已暂停的步骤。"
                                  cancelLabel="保留任务" confirmLabel="取消任务" onConfirm={() => void stopQuotaRecovery(task, true)} />
                              </div>
                            )}
                            {pending && (!phone || phone.canAct("resume")) &&
                              <button type="button" className="ag-takeover-btn" disabled={submittingTakeover}
                                onClick={() => void resumePending(task, pending)}>继续上次接手</button>}
                            {canTakeover && effectiveAllowedAgents.length>0 && <button
                              type="button"
                              className="ag-takeover-btn"
                              onClick={() => handleOpenTakeoverModal(task)}
                            >
                              接手
                            </button>}
                          </div>
                          <div className="ag-paused-reason">
                            {wait ? quotaWaitDetail(wait) : "暂停原因：" + systemText(paused.failure_reason, task.task_id)}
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
                                    {paused.task.mode === "Collab" ? isRev ? "审查" : "执行" : "步骤 " + st.index} ·{" "}
                                    {wait && (isFirst || paused.task.mode === "Parallel")
                                      ? "待自动恢复"
                                      : isFirst
                                      ? "待接手"
                                      : isRev
                                        ? "待审查"
                                        : "后续步骤"}
                                  </span>
                                  <span className="ag-paused-step-meta">
                                    {agentDisplayName(st.agent)} / {modelText} /{" "}
                                    {effText}
                                  </span>
                                  {paused.task.mode !== "Collab" && <span className="ag-paused-step-inst">
                                    {st.instruction.startsWith("请接手任务 " + task.task_id + " 的第") ? systemText(st.instruction, task.task_id) : st.instruction}
                                  </span>}
                                </div>
                              );
                            })}
                          </div>
                        </div>
                      );
                    })}
                  </>
                )}
                <div ref={messagesEndRef} className="ag-stream-end" />
              </div>
            </main>

            {phone && readingHistory && <div className="phone-jump-anchor">
              <button className="phone-jump" aria-label="回到最新消息"
                onClick={() => {
                  if (activeSessionId) {
                    scrollPositionsRef.current.set(activeSessionId, {
                      top: streamRef.current?.scrollHeight ?? 0,
                      readingHistory: false,
                    });
                  }
                  setReadingHistory(false);
                  messagesEndRef.current?.scrollIntoView({ behavior: "instant", block: "end" });
                }}><Icon name="down"/></button>
            </div>}

            {takeoverFeedback && <div className="ag-compose-notices" role="status">{takeoverFeedback}</div>}
            {/* Composer */}
            {(!phone || phone.composer) && <footer className="ag-composer-wrap" onMouseDown={phone ? e=>{
              // Don't bring back the tab bar between pointer down and click.
              if ((e.target as Element).closest("button") && document.activeElement?.matches(".ag-textarea")) e.preventDefault();
            } : undefined} onClickCapture={phone ? e=>{
              if ((e.target as Element).closest("button:not(.ag-send-btn)") && document.activeElement instanceof HTMLTextAreaElement)
                document.activeElement.blur();
            } : undefined}>
              <div className="ag-compose-notices">
                {!effectiveAllowedAgents.length && <div role="status">此会话没有可用的执行成员，仅可查看或记录。请新建会话派发任务。</div>}
                {phone && <>
                  {phone.ready && phone.canControl && !phone.tasks && <button className="phone-enable" onClick={()=>setPanel("options")}>
                    <Icon name="desktop"/>首次派发需电脑授权，查看步骤 <ChevronRight size={14} aria-hidden /></button>}
                  {phone.tasks && !activeLoop && isActiveSessionRunning && <div className="phone-running">
                    <span>{selectedAgent===null ? "正在执行" : chatUnavailable ? "执行中 · 当前连接不支持追加要求" : "执行中 · 发送新要求将打断当前步骤"}</span>
                    {canInterrupt && activeLiveRuns.length<2 && <button disabled={interrupting} onClick={()=>selectStop()}>
                      <Icon name="stop"/>{interrupting?"打断中…":"打断"}</button>}
                  </div>}
                  {recordUnavailable ? <div role="status">当前连接不支持仅记录，请重新选择派发方式。</div> :
                    chatUnavailable && !isActiveSessionRunning && <div role="status">当前连接不支持继续此对话，请新建对话。</div>}

                </>}
                {activeLoop && (activeLoop.pending>0 || activeLoop.current_round===activeLoop.max_rounds) && <div className="ag-loop-controls">
                  {activeLoop.pending>0 && <span>{activeLoop.pending} 条要求待执行</span>}
                  {activeLoop.current_round===activeLoop.max_rounds && <span>已是末轮，追加要求将列为未执行</span>}
                </div>}
                {sendError ? <div className="send-error" role="alert">{sendError}</div> :
                  chatMode && !multiMode && !activeLoop ? <div className="send-error" role="alert">当前电脑不支持这个方式，草稿已保留，请重新选择。</div> :
                  !phone && !activeLoop && isActiveSessionRunning && selectedAgent !== null &&
                  <div className="ag-busy-queue-hint">发送将打断当前步骤并立即执行</div>}
              </div>
              <div className="ag-composer-box">
                <div className="ag-compose-context">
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
                            <FileText size={18} aria-hidden />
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
                            aria-label={"移除附件 " + f.file_name}
                            onClick={() =>
                              setPendingFiles((prev) =>
                                prev.filter((item) => item.tempId !== f.tempId)
                              )
                            }
                          >
                            <Icon name="close" size={16} />
                          </button>
                        </div>
                      ))}
                    </div>
                  )}
                  {multiMode && selectedAgent && <div className="ag-turn-models">
                    {multiMode==="Custom" ? <>
                      <CustomSteps agents={participants} steps={steps} capabilities={capabilities} defaults={loadedSelections}
                        change={steps => editDraft(d => ({...d, steps}))}/>
                      {modelSaveError && <small role="alert">{modelSaveError}</small>}
                    </> : paired ? <>
                      {multiMode==="Loop" && <label className="ag-loop-limit">最多
                        <Select label="最大轮数" value={maxRounds} {...pickerProps("rounds")}
                          onValueChange={value => { if (value !== null) setMaxRounds(value); }}
                          items={[3, 4, 5].map(value => ({value, label: value + " 轮"}))} />
                      </label>}
                      {(["execute","review"] as const).map(role=><RolePicker key={role} role={role}
                        agents={participants} capabilities={capabilities} defaults={loadedSelections}
                        choice={choices[role]} change={choice=>setRoles({...choices,[role]:choice})}/>)}
                      {modelSaveError && <small role="alert">{modelSaveError}</small>}
                    </> : <MessageModels agents={participants}
                      capabilities={capabilities} defaults={loadedSelections} overrides={overrides} change={setOverrides}
                      loading={loadingCaps} error={modelSaveError} reload={()=>void loadModelSettings(true)}/>}
                  </div>}
                </div>
                <div style={{display:"grid", gridTemplateColumns:"minmax(0, 1fr) auto", alignItems:"center"}}>
                <textarea className="ag-textarea" style={{minWidth:0}}
                  rows={phone ? 1 : 2}
                  autoFocus={!phone && isDraftNew}
                  aria-label={phone ? "派发内容" : "消息"}
                  value={inputText}
                  onChange={(e) => setInputText(e.target.value)}
                  onKeyDown={phone ? undefined : handleInputKeyDown}
                  onPaste={handlePaste}
                  placeholder={listening ? "正在听…" : selectedAgent === null ? "仅记录消息" :
                    activeLoop ? "追加要求，本轮继续…" : multiMode==="Loop" ? "输入目标，执行和审查会逐轮进行…" :
                    multiMode==="Custom" ? "想做什么？写一次就好…" :
                    isActiveSessionRunning ? "输入新要求（将打断当前步骤）" :
                    isDraftNew ? "输入消息…" : "继续对话…"}
                />
                {phone && meter}
                </div>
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
                      aria-label="添加图片或文件"
                      title="添加图片或文件"
                      onClick={() => fileInputRef.current?.click()}
                    >
                      <Icon name="add" />{!phone && <span>附件</span>}
                    </button></>}
                    {(!phone || phone.tasks) && <>
                      <div className="ag-project-chip" title={composerProject?.name || "无项目"}>
                        {isDraftNew ? <ComposerPicker label="选择项目" mobile={!!phone} {...panelProps("project")}
                          value={draftProjectId ?? ""} onChange={id => setDraftProjectId(id || null)}
                          items={[{value: "", label: "无项目"}, ...projects.map(p => ({value: p.id, label: p.name}))]}
                          icon={<Icon name="folder" />} />
                          : <span className="ag-fixed-project"><Icon name="folder" /><span>{composerProject?.name || "无项目"}</span></span>}
                      </div>
                      {!activeLoop && <div className="ag-mode-picker">
                        <ComposerPicker<ComposerMode> label="选择成员和执行方式" mobile={!!phone} {...panelProps("mode")}
                          items={modeItems} value={multiMode ?? (chatMode ? "unavailable" : selectedAgent ?? "")}
                          disabled={!effectiveAllowedAgents.length} onChange={mode => {
                            if (mode === "" || mode === "unavailable") return;
                            setSendError(null);
                            if (mode==="Loop" || mode==="Collab" || mode==="Custom" || mode==="Parallel") {
                              setSelectedAgent("Auto"); setChatMode(mode);
                            } else {
                              setChatMode(null); setSelectedAgent(mode);
                            }
                          }} />
                      </div>}
                      {phone ? <button type="button" className="ag-more-options" aria-label="对话选项"
                        aria-expanded={options} aria-haspopup="dialog" onClick={() => setPanel("options")}>
                        <Icon name="more" />
                      </button> : <Popover label="对话选项" trigger={<Icon name="more" />} {...panelProps("options")}>
                        {sendOptions}
                    </Popover>}
                    </>}
                  </div>
                  <div className="ag-toolbar-right">
                    {!phone && meter}
                    {!phone && !activeLoop && isActiveSessionRunning && activeLiveRuns.length<2 && (
                      <button
                        type="button"
                        className="ag-interrupt-btn"
                        disabled={interrupting}
                        title="立即打断当前正在执行的步骤（不影响排队的邮件任务）"
                        onClick={() => selectStop()}
                      >
                        {interrupting ? "打断中..." : "打断"}
                      </button>
                    )}
                    {phone && <button className="phone-mic" aria-label="语音输入" disabled={listening || sending}
                      onClick={()=>void dictate()}><Icon name="mic"/></button>}
                    <button
                      type="button"
                      className="ag-send-btn"
                      aria-label={sending ? "发送中" : selectedAgent === null ? "仅记录" : "发送"}
                      disabled={
                        sending || listening || phone?.offline || chatUnavailable ||
                        (!inputText.trim() && pendingFiles.length === 0)
                      }
                      onClick={() => void handleSendMessage()}
                    >
                      {sending ? <Icon name="more" /> : <Icon name="send" />}
                    </button>
                  </div>
                </div>
              </div>
            </footer>}
            {phone && <PhoneNav canView={phone.canView} onQuota={()=>phone.open("accounts")}/>}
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
        <ChatDialog title="添加项目" open={!phone?.paused} onOpenChange={open => { if (!open) setAddProjectModal(null); }}>
          <form className="ag-chat-form" onSubmit={handleConfirmAddProject}>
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
              <Icon name="folder" /> {addProjectModal.path}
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
                onClick={() => setAddProjectModal(null)}
              >
                取消
              </button>
              <button type="submit" className="ag-btn-primary">
                确认添加
              </button>
            </div>
          </form>
        </ChatDialog>
      )}

      {/* Rename Project Modal */}
      {renameProjectModal && (
        <ChatDialog title="重命名项目" open={!phone?.paused} onOpenChange={open => { if (!open) setRenameProjectModal(null); }}>
          <form className="ag-chat-form" onSubmit={handleConfirmRenameProject}>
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
        </ChatDialog>
      )}

      {confirmDeleteProject && (
        <AlertDialog title="移除项目" open={!phone?.paused}
          description={`确认从列表中移除「${confirmDeleteProject.name}」吗？不会删除磁盘上的文件夹（${confirmDeleteProject.path}）和任何文件。对话会保留，归属清空并回到会话列表。`}
          confirmLabel="仅从列表移除" onConfirm={() => void handleConfirmDeleteProject()}
          onOpenChange={open => { if (!open) setConfirmDeleteProject(null); }} />
      )}

      {moveSessionModal && (
        <ChatDialog title="修改会话归属项目" open={!phone?.paused}
          onOpenChange={open => { if (!open) setMoveSessionModal(null); }}
          description={`为「${moveSessionModal.title}」选择项目。会话中的成员将使用该项目的目录。`}>
          <div className="ag-choice-list">
            <button type="button" aria-pressed={!moveSessionModal.project_id}
              onClick={() => void handleSetSessionProject(moveSessionModal.id, null)}>
              移出项目（回到会话列表）{!moveSessionModal.project_id && <Check size={16} aria-hidden />}
            </button>
            {projects.map(project => (
              <button type="button" key={project.id} aria-pressed={moveSessionModal.project_id === project.id}
                onClick={() => void handleSetSessionProject(moveSessionModal.id, project.id)}>
                <Icon name="folder" />
                <span>{project.name}<small>{project.path}</small></span>
                {moveSessionModal.project_id === project.id && <Check size={16} aria-hidden />}
              </button>
            ))}
          </div>
        </ChatDialog>
      )}

      {confirmInterruptModal && (
        <Dialog open={!phone?.paused} title={"打断当前步骤" +
          (stopRequest && "target" in stopRequest ? activeLiveRuns
            .filter(run => run.target?.live_key === stopRequest.target.live_key)
            .map(run => " · " + agentDisplayName(run.agent)).join("") : "")}
          description="确定打断当前步骤吗？未完成的工作会丢失，已写到磁盘的文件保留。"
          onOpenChange={(open, details) => {
            if (interrupting) details.cancel();
            else if (!open) setStopRequest(undefined);
          }}>
          <div className="ag-modal-actions">
            <button type="button" disabled={interrupting} onClick={() => setStopRequest(undefined)}>取消</button>
            <button type="button" className="ag-btn-danger" disabled={interrupting}
              onClick={() => void handleConfirmInterrupt()}>{interrupting ? "正在打断…" : "确认打断"}</button>
          </div>
        </Dialog>
      )}

      {leaveChat && <Dialog open={!phone?.paused} title="离开当前对话？"
        description="离开会放弃语音输入或未提交的接手说明。"
        onOpenChange={open => { if (!open) { setLeaveChat(null); cancelJump(); } }}>
        <div className="ag-modal-actions">
          <button type="button" onClick={() => { setLeaveChat(null); cancelJump(); }}>取消</button>
          <button type="button" className="ag-btn-danger" onClick={() => { setLeaveChat(null); leaveChat(); }}>放弃并离开</button>
        </div>
      </Dialog>}
      {takeoverModal && (
        <ChatDialog open={!phone?.paused} title={`接手 · ${activeSession?.title}`}
          onOpenChange={(open, details) => {
            if (submittingTakeover) details.cancel();
            else if (!open) closeTakeoverModal();
          }}>
          <form className="ag-chat-form" onSubmit={handleConfirmTakeover}>
            {sendError && <p className="ag-takeover-alert" role="alert">{sendError}</p>}
            <p className="ag-modal-desc" style={{ marginBottom: 12 }}>
              选择谁来接手，已完成的内容会保留。
            </p>
            <div className="ag-modal-field">
              <label>选择接手成员</label>
              <div className="ag-takeover-agents">
                {effectiveAllowedAgents.map((a) => {
                  const selected = takeoverModal.agent === a;
                  return (
                    <button
                      key={a}
                      type="button"
                      className={`ag-agent-toggle ${
                        selected ? "ag-agent-toggle-on" : ""
                      }`}
                      aria-pressed={selected}
                      onClick={() => changeTakeoverConfig(a)}
                    >
                      {selected && <Check size={16} aria-hidden />}
                      {agentDisplayName(a)}
                    </button>
                  );
                })}
              </div>
            </div>
            <div className="ag-modal-field">
              <div className="ag-modal-field-head">
                <span>模型</span>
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
              <ModelPicker label="接手模型" models={takeoverModels} model={takeoverModal.model}
                defaultModel={originalModel || takeoverDefaultModel} effort={takeoverModal.effort}
                efforts={model => takeoverLiveEfforts(takeoverCap,model)}
                onChange={(model,effort) => setTakeoverModal(prev => prev && {...prev,model,effort})}/>
              {takeoverModelQuery.status !== "loading" &&
                takeoverModels.length > 0 &&
                effectiveTakeoverModel &&
                takeoverEfforts.length === 0 && (
                  <p className="ag-takeover-status" role="status">
                    未查到模型 {effectiveTakeoverModel} 的可用推理强度，请在上方选择实时模型或刷新。
                  </p>
                )}
            </div>
            {(phone || takeoverModal.paused.task.mode !== "Serial") && <div className="ag-modal-field">
              <label htmlFor="takeover-extra">补充要求（可选）</label>
              <textarea id="takeover-extra" rows={3} value={takeoverModal.extra}
                onChange={e=>setTakeoverModal({...takeoverModal, extra:e.target.value})}/>
            </div>}
            <div className="ag-modal-actions" style={{ marginTop: 14 }}>
              <button
                type="button"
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
        </ChatDialog>
      )}

      {logBatch !== null && activeSession && (
        <ChatDialog title={activeSession.title + " · 原始日志"} open={!phone?.paused}
          onOpenChange={open => { if (!open) setLogBatch(null); }}>
          <div className="ag-logs">
            {logItems.length > 0 && <Select label="选择日志" value={logBatch || null} placeholder="选择日志"
              {...pickerProps("logs")} onValueChange={value => { if (value) openLogs(value); }}
              items={logItems.map(item => ({
                value: item.batch!, label: batchName(item) + " · " + new Date(item.at).toLocaleString(),
              }))} />}
            <pre>{sessionBatches.error || (batchLogs[logBatch]?.loading || sessionBatches.loading && !logBatch ? "正在读取…" :
              batchLogs[logBatch]?.lines.join("\n") || (logItems.length ? "请选择一条记录" : "暂无日志"))}</pre>
            <div className="ag-modal-actions">
              {phone && report && <button onClick={()=>phone.open(report)}>{report.label}</button>}
              {logBatch && <button onClick={()=>openLogs(logBatch)}>刷新</button>}
              <button onClick={()=>setLogBatch(null)}>关闭</button>
            </div>
          </div>
        </ChatDialog>
      )}
      {sessionMenu && (
        <Sheet title={sessionMenu.title} open={!phone?.paused} onOpenChange={open => { if (!open) setSessionMenu(null); }}>
          <div className="ag-choice-list">
            <button type="button" onClick={() => { setMoveSessionModal(sessionMenu); setSessionMenu(null); }}>
              <Icon name="folder" />更改所属项目
            </button>
            <button type="button" className="ag-destructive" onClick={() => {
              setConfirmDeleteSession(sessionMenu);
              setSessionMenu(null);
            }}><Trash2 size={18} strokeWidth={1.75} aria-hidden />删除对话</button>
            <button type="button" onClick={() => setSessionMenu(null)}>取消</button>
          </div>
        </Sheet>
      )}

      {confirmDeleteSession && (
        <AlertDialog open={!phone?.paused} title="删除会话"
          description={`确认删除「${confirmDeleteSession.title}」吗？该会话的历史消息与本地附件将被移除，不可恢复。`}
          confirmLabel="确认删除" onConfirm={() => void handleConfirmDelete()}
          onOpenChange={open => { if (!open) setConfirmDeleteSession(null); }} />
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
                  onClick={() => void handleOpenFile(lightboxAtt.filePath)}
                >
                  用默认程序打开
                </button>
                <button
                  type="button"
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
