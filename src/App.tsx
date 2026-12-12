import { quotaWaitDetail, quotaWaitLabel, remainingPausedSteps } from "./quotaWait";
import React, { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { MarkdownView, normalizeLocalPathKey } from "./MarkdownView";
import { CodexAccountsSettings } from "./CodexAccountsSettings";
import type {
  AgentCapability,
  AgentKind,
  AgentModelSelection,
  AppConfig,
  AppSnapshot,
  Attachment,
  AttachmentUpload,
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

const ALL_AGENTS: AgentKind[] = ["Gemini", "Gpt", "DeepSeek"];
const CUSTOM_MODEL_SENTINEL = "__CUSTOM_MODEL__";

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
  attachments: Attachment[]
): string {
  if (!content) return "";
  const renderedKeys = collectHiddenImageKeys(attachments);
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

function getAvailableEffortsForModel(
  cap: AgentCapability,
  modelName: string
): string[] {
  const trimmed = modelName.trim();
  const specific = cap.model_efforts?.[trimmed];
  if (specific && specific.length > 0) {
    return specific;
  }
  return [];
}

function defaultEffortForModel(cap: AgentCapability | undefined, model: string): string {
  if (!cap) return "";
  const available = getAvailableEffortsForModel(cap, model);
  const preferred = cap.model_default_efforts?.[model];
  return (preferred && available.includes(preferred) ? preferred : null) || available.find((e) => e === "medium") || available[0] || "";
}

function formatEffortLabel(agentName: string, effort: string): string {
  if (agentName === "DeepSeek" && effort === "none") {
    return "none（关闭思考）";
  }
  return effort;
}

function buildEditableSelections(
  caps: AgentCapability[],
  stored: Record<string, AgentModelSelection>
): Record<string, AgentModelSelection> {
  const next: Record<string, AgentModelSelection> = {};
  for (const cap of caps) {
    const existing = stored[cap.name];
    const model = existing?.model?.trim() || cap.models[0] || "";
    const available = getAvailableEffortsForModel(cap, model);
    let effort = existing?.effort?.trim().toLowerCase() || "";
    if (!effort || !available.includes(effort)) {
      effort =
        available.find((e) => e === "medium" || e === "high") ||
        available[0] ||
        "high";
    }
    next[cap.name] = {
      model,
      effort,
      available_efforts: available,
    };
  }
  return next;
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

export default function App() {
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

  const checkForUpdates = async (manual = true) => {
    if (updateBusyRef.current) return;
    updateBusyRef.current = true;
    setUpdateBusy(true);
    setUpdateMessage("正在检查更新…");
    try {
      const update = await check({ timeout: 20000 });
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
  const [isDraftNew, setIsDraftNew] = useState(false);
  const [draftTitle, setDraftTitle] = useState("");
  const [draftAllowed, setDraftAllowed] = useState<AgentKind[]>([...ALL_AGENTS]);
  const [draftProjectId, setDraftProjectId] = useState<string | null>(null);
  const [confirmDeleteSession, setConfirmDeleteSession] = useState<Session | null>(null);

  // Projects sidebar state & modals
  const [collapsedProjects, setCollapsedProjects] = useState<Record<string, boolean>>({});
  const [visibleUncategorizedCount, setVisibleUncategorizedCount] = useState(10);
  const lastUncategorizedScrollTop = useRef(0);
  const [addProjectModal, setAddProjectModal] = useState<{
    path: string;
    name: string;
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
  const [inputText, setInputText] = useState("");
  const [selectedAgent, setSelectedAgent] = useState<DispatchTarget | null>("Auto");
  const [pendingFiles, setPendingFiles] = useState<PendingAttachment[]>([]);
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
  } | null>(null);
  const [submittingTakeover, setSubmittingTakeover] = useState(false);

  useEffect(() => {
    if (!takeoverModal) return;
    const cap = capabilities.find((c) => c.agent === takeoverModal.agent);
    const available = cap?.model_efforts?.[takeoverModal.model] ?? [];
    if (available.length && !available.includes(takeoverModal.effort)) {
      setTakeoverModal((prev) => prev ? { ...prev, effort: defaultEffortForModel(cap, prev.model) } : null);
    }
  }, [capabilities, takeoverModal]);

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
    let unlistenState: (() => void) | null = null;
    let unlistenLive: (() => void) | null = null;

    invoke<AppSnapshot>("get_snapshot")
      .then((snap) => {
        setSnapshot(snap);
        setLiveRuns(snap.live_runs ?? []);
        setGmailAccount(snap.config.gmail_account ?? "");
        setGmailPassword(snap.config.gmail_app_password);
        setDeepseekKey(snap.config.deepseek_api_key);
        setPollInterval(snap.config.poll_interval_secs || 30);
        setContextMaxMessages(snap.config.context_max_messages || 100);
        setContextMaxKb(snap.config.context_max_kb || 200);
        setContextQuotaPercent(snap.config.context_quota_percent || 50);
        setPermissionMode(snap.config.permission_mode ?? "FullControl");
        if (!initializedSelectionRef.current) {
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
      .catch((err) => {
        console.error("get_snapshot failed:", err);
      });

    listen<AppSnapshot>("harness:state-changed", (event) => {
      setSnapshot(event.payload);
      setLiveRuns(event.payload.live_runs ?? []);
      setPermissionMode(event.payload.config.permission_mode ?? "FullControl");
    }).then((fn) => {
      unlistenState = fn;
    });

    listen<LiveStepRun[]>("harness:live-runs-changed", (event) => {
      setLiveRuns(event.payload ?? []);
    }).then((fn) => {
      unlistenLive = fn;
    });

    return () => {
      if (unlistenState) unlistenState();
      if (unlistenLive) unlistenLive();
    };
  }, []);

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
    if (!isDraftNew && activeSessionId && sessions.length > 0 && !activeSession) {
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
    if (activeSession && activeSession.allowed_agents.length > 0) {
      return activeSession.allowed_agents;
    }
    return ALL_AGENTS;
  }, [isDraftNew, draftAllowed, activeSession]);

  // Ensure selected dispatch target is always permitted in the active session
  useEffect(() => {
    if (
      selectedAgent &&
      selectedAgent !== "Auto" &&
      !effectiveAllowedAgents.includes(selectedAgent)
    ) {
      setSelectedAgent("Auto");
    }
  }, [selectedAgent, effectiveAllowedAgents]);

  const messages = activeSession?.messages ?? [];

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
        (acc, r) => acc + r.events.length + (r.pending_approval ? 1 : 0),
        0
      ),
    [activeLiveRuns]
  );

  useEffect(() => {
    messagesEndRef.current?.scrollIntoView({ behavior: "smooth" });
  }, [
    activeSessionId,
    messages.length,
    activeLiveRuns.length,
    activePausedTasks.length,
    liveEventCount,
  ]);

  // Lazy-load image attachment thumbnails from local app data dir via Tauri command
  useEffect(() => {
    const needed: Attachment[] = [];
    for (const msg of messages) {
      for (const att of msg.attachments ?? []) {
        if (att.is_image && !imageUrls[att.file_path]) {
          needed.push(att);
        }
      }
    }
    if (needed.length === 0) return;

    let cancelled = false;
    for (const att of needed) {
      invoke<string>("read_attachment_data_url", { filePath: att.file_path })
        .then((url) => {
          if (!cancelled) {
            setImageUrls((prev) =>
              prev[att.file_path] ? prev : { ...prev, [att.file_path]: url }
            );
          }
        })
        .catch(() => {
          // Ignore missing files gracefully
        });
    }
    return () => {
      cancelled = true;
    };
  }, [messages, imageUrls]);

  // Esc closes modals / lightbox
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (lightboxAtt) setLightboxAtt(null);
        else if (confirmInterruptModal) setConfirmInterruptModal(false);
        else if (takeoverModal) setTakeoverModal(null);
        else if (confirmDeleteSession) setConfirmDeleteSession(null);
        else if (confirmDeleteProject) setConfirmDeleteProject(null);
        else if (addProjectModal) setAddProjectModal(null);
        else if (renameProjectModal) setRenameProjectModal(null);
        else if (moveSessionModal) setMoveSessionModal(null);
      }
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
  ]);

  const applyLoadedPayload = (payload: ModelSettingsPayload) => {
    setCapabilities(payload.capabilities);
    const built = buildEditableSelections(
      payload.capabilities,
      payload.selections
    );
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
    setShowSettings((prev) => {
      const next = !prev;
      if (next) {
        setModelSaveMsg(null);
        setModelSaveError(null);
        setModelWarnings([]);
        setPermSaveMessage(null);
        void loadModelSettings(false).then(() => loadModelSettings(true));
      }
      return next;
    });
  };

  const handleStartNewDraft = (projectId: string | null = null) => {
    setShowSettings(false);
    setIsDraftNew(true);
    setActiveSessionId(null);
    setDraftTitle("");
    setDraftAllowed([...ALL_AGENTS]);
    setDraftProjectId(projectId);
    setSendError(null);
    setPendingFiles([]);
    setInputText("");
  };

  const handleSelectSession = (sessionId: string) => {
    setShowSettings(false);
    setIsDraftNew(false);
    setActiveSessionId(sessionId);
    setSendError(null);
  };

  const handleToggleDraftAgent = (agent: AgentKind) => {
    setDraftAllowed((prev) => {
      if (prev.includes(agent)) {
        if (prev.length <= 1) return prev;
        return prev.filter((a) => a !== agent);
      }
      return ALL_AGENTS.filter((a) => prev.includes(a) || a === agent);
    });
  };

  // --- Project Actions ---
  const handlePickProjectFolder = async () => {
    setProjectError(null);
    try {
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
    if (!addProjectModal) return;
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
    if (!renameProjectModal) return;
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
    if (!confirmDeleteProject) return;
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
    if (!confirmDeleteSession) return;
    const targetId = confirmDeleteSession.id;
    try {
      const updated = await invoke<AppSnapshot>("delete_session", {
        sessionId: targetId,
      });
      setSnapshot(updated);
      if (activeSessionId === targetId) {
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
      });
      setSnapshot(updated);
      setGmailAccount(updated.config.gmail_account ?? "");
      setPollInterval(updated.config.poll_interval_secs);
      setContextMaxMessages(updated.config.context_max_messages || 100);
      setContextMaxKb(updated.config.context_max_kb || 200);
      setContextQuotaPercent(updated.config.context_quota_percent || 50);
      setPermissionMode(updated.config.permission_mode ?? "FullControl");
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
    setPermissionMode(mode);
    void persistConfig(mode, "perm");
  };

  const handleModelChange = (
    cap: AgentCapability,
    newModel: string,
    isCustomMode: boolean
  ) => {
    const available = getAvailableEffortsForModel(cap, newModel);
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
      const available = getAvailableEffortsForModel(cap, model);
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
      newAgent === "DeepSeek" && cap?.models.includes("deepseek-flash")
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

    const payload: Record<string, AgentModelSelection> = {};
    for (const cap of capabilities) {
      const sel = selectionsDraft[cap.name];
      const model = (sel?.model ?? "").trim();
      if (!model) {
        setModelSaveError(`${cap.name} 的模型名不能为空`);
        return;
      }
      const available = getAvailableEffortsForModel(cap, model);
      const effort = (sel?.effort ?? available[0] ?? "high").trim();
      payload[cap.name] = {
        model,
        effort,
        available_efforts: available,
      };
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
        setSendError(String(err));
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

  const handleOpenFile = async (filePath: string) => {
    try {
      await invoke("open_attachment", { filePath });
    } catch (err) {
      setSendError(`打开文件失败: ${String(err)}`);
    }
  };

  const isActiveSessionRunning =
    !isDraftNew &&
    Boolean(
      (activeSession && activeSession.running_count > 0) ||
        activeLiveRuns.length > 0
    );

  const handleSendMessage = async () => {
    const trimmed = inputText.trim();
    if ((!trimmed && pendingFiles.length === 0) || sending) {
      return;
    }
    setSending(true);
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
        selectedAgent: selectedAgent,
        attachments: uploads,
      });
      setSnapshot(result.snapshot);
      if (isDraftNew) {
        setIsDraftNew(false);
        setActiveSessionId(result.session_id);
        setDraftTitle("");
        if (draftProjectId) {
          setCollapsedProjects((prev) => ({ ...prev, [draftProjectId]: false }));
        }
      }
      setInputText("");
      setPendingFiles([]);
    } catch (err) {
      const msg = String(err);
      setSendError(`发送失败: ${msg}`);
    } finally {
      setSending(false);
    }
  };

  const handleConfirmInterrupt = async () => {
    if (!activeSessionId || interrupting) return;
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

  const handleOpenTakeoverModal = async (task: TaskRecord) => {
    const paused = task.paused_state;
    if (!paused) return;
    const step = paused.task.steps[paused.failed_step_pos];
    const preferredAgent = step?.agent ?? paused.failed_agent;
    const cap = capabilities.find((c) => c.agent === preferredAgent);
    const model = step?.model || selectionsDraft[agentDisplayName(preferredAgent)]?.model || cap?.models[0] || "";
    setTakeoverModal({
      task,
      paused,
      agent: preferredAgent,
      model,
      effort: step?.effective_effort || step?.effort.toLowerCase() || defaultEffortForModel(cap, model),
    });
    try {
      const payload = await invoke<ModelSettingsPayload>("get_model_settings", { refresh: true });
      setCapabilities(payload.capabilities);
    } catch (err) {
      setSendError(`模型列表刷新失败：${String(err)}`);
    }
  };

  const changeTakeoverConfig = (agent: AgentKind, model?: string) => {
    setTakeoverModal((prev) => {
      if (!prev) return null;
      const step = prev.paused.task.steps[prev.paused.failed_step_pos];
      const cap = capabilities.find((c) => c.agent === agent);
      const nextModel = model ?? (agent === step?.agent ? step.model : selectionsDraft[agentDisplayName(agent)]?.model) ?? cap?.models[0] ?? "";
      const available = cap ? getAvailableEffortsForModel(cap, nextModel) : [];
      const effort = available.includes(prev.effort) ? prev.effort : defaultEffortForModel(cap, nextModel);
      return { ...prev, agent, model: nextModel, effort };
    });
  };

  const handleConfirmTakeover = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!takeoverModal || !activeSessionId || submittingTakeover) return;
    setSubmittingTakeover(true);
    setSendError(null);
    try {
      const updated = await invoke<AppSnapshot>("takeover_paused_task", {
        sessionId: activeSessionId,
        taskId: takeoverModal.task.task_id,
        agent: takeoverModal.agent,
        modelOverride: takeoverModal.model.trim() || null,
        effortOverride: takeoverModal.effort.trim() || null,
        extraInstruction: null,
      });
      setSnapshot(updated);
      setTakeoverModal(null);
    } catch (err) {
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
        <div className="ag-session-row1">
          <span className="ag-session-title" title={sess.title}>
            {sess.title}
          </span>
          <span className="ag-session-time">
            {formatShortTime(sess.updated_at)}
          </span>
        </div>
        <div className="ag-session-row2">
          <div className="ag-session-agents">
            {(sess.allowed_agents?.length ? sess.allowed_agents : ALL_AGENTS).map(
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
              📁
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

  return (
    <div className="ag-shell">
      {/* Left Sidebar (Antigravity-inspired Projects + Conversations) */}
      <aside className="ag-sidebar">
        <div className="ag-sidebar-top">
          <div className="ag-brand">
            <span className="ag-brand-mark">H</span>
            <span className="ag-brand-name">Harness</span>
            {permissionMode === "AskApproval" && (
              <span
                className="ag-perm-badge"
                title="全局权限：请求申请（敏感操作前询问批准）"
              >
                审批
              </span>
            )}
          </div>
          <button
            type="button"
            className={`ag-new-chat-btn ${
              isDraftNew && !draftProjectId && !showSettings ? "ag-new-chat-btn-active" : ""
            }`}
            onClick={() => handleStartNewDraft(null)}
          >
            <span className="ag-plus">＋</span>
            <span>新建对话</span>
          </button>
        </div>

        <div className="ag-sidebar-scroll">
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
                        <span className="ag-project-folder">📁</span>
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
            <div className="ag-session-list" onScroll={(event) => {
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
            </div>
          </div>
        </div>

        <div className="ag-sidebar-footer">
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
            onClick={handleToggleSettings}
          >
            {showSettings ? "返回对话" : "设置"}
          </button>
        </div>
      </aside>

      {/* Main Workspace */}
      <div
        className="ag-main"
        onDragEnter={handleDragEnter}
        onDragOver={handleDragOver}
        onDragLeave={handleDragLeave}
        onDrop={handleDrop}
      >
        {/* Top Bar */}
        <header className="ag-topbar">
          <div className="ag-topbar-info">
            {showSettings ? (
              <div className="ag-topbar-title">设置</div>
            ) : isDraftNew ? (
              <div className="ag-draft-header">
                <input
                  type="text"
                  className="ag-draft-title-input"
                  value={draftTitle}
                  onChange={(e) => setDraftTitle(e.target.value)}
                  placeholder="新对话标题（可空，默认取首条消息前 20 字）"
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
                  {ALL_AGENTS.map((a) => {
                    const checked = draftAllowed.includes(a);
                    const meta = MEMBER_META[a];
                    return (
                      <button
                        key={a}
                        type="button"
                        className={`ag-agent-toggle ${checked ? "ag-agent-toggle-on" : ""}`}
                        style={
                          checked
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
            onClick={handleToggleSettings}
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
                <div className="form-row">
                  <label htmlFor="gmail-account">Gmail 账号</label>
                  <input
                    id="gmail-account"
                    type="email"
                    value={gmailAccount}
                    onChange={(e) => setGmailAccount(e.target.value)}
                    placeholder="you@gmail.com"
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="gmail-pw">Gmail 应用专用密码</label>
                  <input
                    id="gmail-pw"
                    type="password"
                    value={gmailPassword}
                    onChange={(e) => setGmailPassword(e.target.value)}
                    placeholder="16 位应用专用密码"
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="ds-key">DeepSeek API key</label>
                  <input
                    id="ds-key"
                    type="password"
                    value={deepseekKey}
                    onChange={(e) => setDeepseekKey(e.target.value)}
                    placeholder="sk-..."
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="poll-interval">轮询间隔（秒）</label>
                  <input
                    id="poll-interval"
                    type="number"
                    min={5}
                    value={pollInterval}
                    onChange={(e) => setPollInterval(Number(e.target.value))}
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
                    onChange={(e) => setContextMaxMessages(Number(e.target.value))}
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
                    onChange={(e) => setContextMaxKb(Number(e.target.value))}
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
                    onChange={(e) => setContextQuotaPercent(Number(e.target.value))}
                  />
                </div>
                <div className="form-actions">
                  <button type="submit" className="ag-btn-primary">
                    保存基础设置
                  </button>
                  {saveMessage && <span className="save-msg">{saveMessage}</span>}
                </div>
              </form>

              <CodexAccountsSettings />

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
                    <li>
                      <strong>DeepSeek (claude)</strong>：完全控制使用{" "}
                      <code>--dangerously-skip-permissions</code>；请求申请使用{" "}
                      <code>--permission-mode default --permission-prompt-tool stdio</code>。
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
                  {capabilities.map((cap) => {
                    const sel = selectionsDraft[cap.name];
                    const modelVal = sel?.model ?? "";
                    const isInList = cap.models.includes(modelVal);
                    const isCustom =
                      Boolean(customInputAgents[cap.name]) ||
                      (Boolean(modelVal) && !isInList);
                    const selectVal = isCustom ? CUSTOM_MODEL_SENTINEL : modelVal;
                    const availableEfforts = getAvailableEffortsForModel(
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
                    <span className="router-config-title">邮件解析兜底（DeepSeek）</span>
                    <label className="router-toggle-label">
                      <input
                        type="checkbox"
                        checked={llmParserFallbackDraft}
                        onChange={(e) => setLlmParserFallbackDraft(e.target.checked)}
                      />
                      <span>
                        {llmParserFallbackDraft
                          ? "已开启（规则解析成功不调模型；仅规则失败时用模型读懂邮件并严格校验）"
                          : "已关闭（仅使用规则解析，失败时直接提示）"}
                      </span>
                    </label>
                  </div>

                  {(() => {
                    const routerCap =
                      capabilities.find(
                        (c) => c.name === semanticRouterDraft.agent
                      ) ?? capabilities[0];
                    const modelsList = routerCap?.models ?? [];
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
                              <option value="DeepSeek">DeepSeek</option>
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
            <main className="ag-stream">
              <div className="ag-stream-inner">
                {isDraftNew ? (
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
                ) : messages.length === 0 && activeLiveRuns.length === 0 ? (
                  <div className="ag-welcome">
                    <p className="ag-welcome-sub">
                      暂无消息，在下方输入内容或添加附件开始对话。
                    </p>
                  </div>
                ) : (
                  <>
                    {messages.map((msg) => {
                      const meta = MEMBER_META[msg.sender] ?? MEMBER_META.Muse;
                      if (msg.is_status) {
                        return (
                          <div key={msg.id} className="ag-status-line">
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
                      const displayContent = formatDisplayMessageContent(
                        msg.content,
                        atts
                      );
                      const hiddenImageKeys = collectHiddenImageKeys(atts);
                      const procEvents = msg.process_events ?? [];
                      const isProcExpanded = Boolean(expandedProcessMsgs[msg.id]);

                      return (
                        <div
                          key={msg.id}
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
                              <span className="ag-msg-time">{msg.timestamp}</span>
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
                            {imgAtts.length > 0 && (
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
                            {fileAtts.length > 0 && (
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
                    })}

                    {/* Live Antigravity-style Step Logs for Active Runs (disappear automatically on completion) */}
                    {activeLiveRuns.map((run) => {
                      const meta = MEMBER_META[run.agent];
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
                                    : run.events.length > 0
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
                              {run.events.length === 0 ? (
                                <div className="ag-step-placeholder">
                                  正在分析任务并准备执行…
                                </div>
                              ) : (
                                run.events.map((ev) =>
                                  renderProcessEventRow(ev, run.run_id, false)
                                )
                              )}
                            </div>

                            {/* Interactive Approval Prompt inside Chat */}
                            {pending && (
                              <div className="ag-approval-box">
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
                                <div className="ag-approval-actions">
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
                                </div>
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
                        <div key={task.task_id} className="ag-paused-card">
                          <div className="ag-paused-head">
                            <div className="ag-paused-head-left">
                              <span className="ag-paused-pill">{quotaWaitLabel(wait)}</span>
                              <span className="ag-paused-title">
                                任务 {task.task_id} · 步骤{" "}
                                {failedStep?.index ?? paused.failed_step_pos + 1}（
                                {agentDisplayName(paused.failed_agent)}）{wait ? "" : "执行失败"}
                              </span>
                            </div>
                            {wait && (
                              <div className="ag-quota-actions">
                                <button type="button" onClick={() => stopQuotaRecovery(task, false)}>暂停自动恢复</button>
                                <button type="button" onClick={() => stopQuotaRecovery(task, true)}>取消任务</button>
                              </div>
                            )}
                            <button
                              type="button"
                              className="ag-takeover-btn"
                              onClick={() => handleOpenTakeoverModal(task)}
                            >
                              接手
                            </button>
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

            {/* Floating Antigravity-style Composer */}
            <footer className="ag-composer-wrap">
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
                  rows={2}
                  value={inputText}
                  onChange={(e) => setInputText(e.target.value)}
                  onKeyDown={handleInputKeyDown}
                  onPaste={handlePaste}
                  placeholder={
                    selectedAgent === "Auto"
                      ? "输入消息，自动路由给本会话内最合适的准入 Agent（Enter 发送，Shift+Enter 换行，Ctrl+V 粘贴图片）"
                      : selectedAgent
                        ? `输入消息发给 ${agentDisplayName(
                            selectedAgent
                          )}（Enter 发送，Shift+Enter 换行，可拖拽或粘贴文件）`
                        : "输入消息记录，或 @Gemini / @GPT / @DeepSeek 派发（Enter 发送，Shift+Enter 换行）"
                  }
                />

                <div className="ag-composer-toolbar">
                  <div className="ag-toolbar-left">
                    <input
                      ref={fileInputRef}
                      type="file"
                      multiple
                      style={{ display: "none" }}
                      onChange={handleFileInputChange}
                    />
                    <button
                      type="button"
                      className="ag-attach-btn"
                      title="添加图片或文件"
                      onClick={() => fileInputRef.current?.click()}
                    >
                      📎 附件
                    </button>

                    <div className="ag-picker-group">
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
                    </div>
                  </div>

                  <div className="ag-toolbar-right">
                    {sendError ? (
                      <span className="send-error">{sendError}</span>
                    ) : (
                      isActiveSessionRunning &&
                      selectedAgent !== null && (
                        <span className="ag-busy-queue-hint">
                          发送将打断当前步骤并立即执行
                        </span>
                      )
                    )}
                    {isActiveSessionRunning && (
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
                    <button
                      type="button"
                      className="ag-send-btn"
                      disabled={
                        sending ||
                        (!inputText.trim() && pendingFiles.length === 0)
                      }
                      onClick={() => void handleSendMessage()}
                    >
                      {sending ? "发送中..." : "发送"}
                    </button>
                  </div>
                </div>
              </div>
            </footer>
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
            <div className="ag-modal-path" title={addProjectModal.path}>
              📁 {addProjectModal.path}
            </div>
            <div className="ag-modal-field">
              <label htmlFor="proj-name-input">项目名称</label>
              <input
                id="proj-name-input"
                type="text"
                autoFocus
                value={addProjectModal.name}
                onChange={(e) =>
                  setAddProjectModal((prev) =>
                    prev ? { ...prev, name: e.target.value } : null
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
          onClick={() => !submittingTakeover && setTakeoverModal(null)}
        >
          <form
            className="ag-modal"
            onClick={(e) => e.stopPropagation()}
            onSubmit={handleConfirmTakeover}
          >
            <div className="ag-modal-title">
              接手任务 {takeoverModal.task.task_id}
            </div>
            <p className="ag-modal-desc" style={{ marginBottom: 12 }}>
              选择接手步骤{" "}
              {takeoverModal.paused.task.steps[
                takeoverModal.paused.failed_step_pos
              ]?.index ?? takeoverModal.paused.failed_step_pos + 1}{" "}
              的 Agent（将在当前会话上下文中继续完成，随后按原 DISPATCH 顺序独立执行剩余步骤并发送 DONE）。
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
              <label htmlFor="takeover-model-input">模型</label>
              <input
                id="takeover-model-input"
                type="text"
                list="takeover-models"
                value={takeoverModal.model}
                onChange={(e) => changeTakeoverConfig(takeoverModal.agent, e.target.value)}
              />
              <datalist id="takeover-models">
                {(capabilities.find((c) => c.agent === takeoverModal.agent)?.models ?? []).map((model) => <option key={model} value={model} />)}
              </datalist>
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
                <option value="">沿用原步骤强度</option>
                {(capabilities.find((c) => c.agent === takeoverModal.agent)?.model_efforts?.[takeoverModal.model] ?? []).map((effort) => <option key={effort} value={effort}>{effort}</option>)}
              </select>
            </div>
            <div className="ag-modal-actions" style={{ marginTop: 14 }}>
              <button
                type="button"
                className="ag-btn-ghost"
                disabled={submittingTakeover}
                onClick={() => setTakeoverModal(null)}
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
      {lightboxAtt && (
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
