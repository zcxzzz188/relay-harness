import type { LiveStepRun, Session } from "../types";

export class WorkspacePaused extends Error {}

// Bound read-only status requests even if Android lost the WebView callback.
// Never retry a write, permission prompt or pairing operation this way.
export async function boundedRefresh<T>(request:Promise<T>, ms=22000):Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([request, new Promise<never>((_,reject)=>{
      timer=setTimeout(()=>reject(new Error("连接状态查询超时")),ms);
    })]);
  } finally { clearTimeout(timer); }
}

// Retry a confirmation while a background poll holds the single native slot.
// Native "busy" rejects before sending, so retrying with the same key is safe.
export async function sendWhenIdle<T extends { state: string }>(
  call: () => Promise<T>,
  options: { waitMs?: number; timeoutMs?: number; stopped?: () => boolean } = {},
): Promise<T> {
  const waitMs = options.waitMs ?? 200;
  const deadline = Date.now() + (options.timeoutMs ?? 10000);
  let reply = await call();
  while (reply.state === "busy" && !options.stopped?.() && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, waitMs));
    if (options.stopped?.() || Date.now() >= deadline) break;
    reply = await call();
  }
  return reply;
}

// Keep a per-character receipt marker only while a send is in flight. Each input
// event replaces a contiguous range. New characters never belong to the receipt.
export function editSentMask(before:string, after:string, sent:boolean[]) {
  const prev=Array.from(before), next=Array.from(after);
  const common=Math.min(prev.length,next.length);
  let head=0,tail=0;
  while(head<common && prev[head]===next[head]) head++;
  while(tail<common-head && prev[prev.length-1-tail]===next[next.length-1-tail]) tail++;
  return sent.slice(0,head).concat(Array(next.length-head-tail).fill(false),sent.slice(prev.length-tail));
}

export type DesktopMeta = {
  desktop_version: string;
  instance_id: string;
  receipt_scope?: string;
  permissions: string[];
  features?: string[];
  protocol_major?: number;
  protocol_minor?: number;
};

// Wire values can include future enum names, even keys inherited from Object.
export function protocolLabel(labels: Record<string, string>, code: string) {
  return Object.prototype.hasOwnProperty.call(labels, code) ? labels[code] : undefined;
}

export function isConnectionLoss(state: string) {
  return ["offline", "interrupted", "relay_error", "desktop_offline", "relay_connect_timeout",
    "desktop_contact_timeout", "desktop_verify_timeout", "unavailable"].includes(state);
}

const readOnlyWorkspaceCommands = new Set([
  "get_snapshot",
  "get_turn_receipt",
  "get_session_messages",
  "get_session_batches",
  "get_task_alert",
  "read_attachment_data_url",
  "get_model_settings",
  "browse_projects",
  "task_logs",
]);

export function isReadOnlyWorkspaceCommand(cmd: string) {
  return readOnlyWorkspaceCommands.has(cmd);
}

export function nextConnectionLoss(streak: number, failed: boolean, threshold = 2) {
  if (!failed) return { streak: 0, offline: false };
  const next = streak + 1;
  return { streak: next, offline: next >= threshold };
}

export function interruptedNotice(pairing: boolean) {
  return pairing ? "配对连接中断，请重新生成二维码并扫码。" : "连接中断，正在重新连接。请先核对已提交的操作。";
}

export function mergeConnection<T extends {state:string;paired:boolean;meta?:DesktopMeta}>(prev:T,next:T):T {
  // After revocation Android clears the pairing. Its next status adds no new information.
  if (prev.state==="revoked" && next.state==="unpaired") return prev;
  if (next.state==="busy" || next.state==="limited") {
    return next.paired && !prev.paired ? {...prev,paired:true} : prev;
  }
  if (!isConnectionLoss(next.state)) return next;
  if (prev.meta) return prev;
  return {...next,paired:prev.paired || next.paired};
}

export function collaborationSelected(mode:string|null, button:"Serial"|"Parallel") {
  return mode===button || (button==="Serial" && mode==="ReverseSerial");
}

// A pending serial takeover can be resumed as-is or edited inside the same entry.
export function canReplaceTakeover(mode:string|undefined, actions:string[], pending=false) {
  return pending && ["串行","Serial"].includes(mode ?? "") && actions.includes("resume") && actions.includes("takeover");
}

export function visibleActions(mode:string|undefined, actions:string[], pending=false) {
  if (!["串行","Serial"].includes(mode ?? "") || !actions.includes("takeover") || !actions.includes("resume")) return actions;
  return actions.filter(a=>a!==(pending?"takeover":"resume"));
}

export function chooseModel<T extends {agent:string;model:string;preferred:boolean}>(models:T[],agent:string,model?:string) {
  const options=models.filter(m=>m.agent===agent);
  const name=model?.trim();
  return name ? options.find(m=>m.model===name) : options.find(m=>m.preferred) ?? options[0];
}

const basicActions = ["pause", "resume", "takeover"];
const taskActions = [...basicActions, "interrupt", "message", "correct", "approval"];

// v1.0 only announced tasks, task_control and accounts. Keep app-version
// inference confined to those peers, even when a negotiated list is empty.
export function mobileCapabilities(meta?: DesktopMeta) {
  const protocolMinor = meta?.protocol_minor ?? 0;
  const legacy = protocolMinor === 0;
  const valid = (meta?.protocol_major ?? 1) === 1 && Number.isInteger(protocolMinor) && protocolMinor >= 0;
  const view = valid && !!meta?.permissions.includes("view");
  const has = (name: string) => view && !!meta?.features?.includes(name);
  const [major, minor, patch] = legacy ? (meta?.desktop_version ?? "").split(".").map(Number) : [];
  const since21 = major > 2 || major === 2 && minor >= 1;
  const since22 = major > 2 || major === 2 && minor >= 2;
  const since226 = major > 2 || major === 2 && (minor > 2 || minor === 2 && patch >= 6);

  const canList = has("tasks");
  const canControl = canList && has("task_control");
  const canDispatch = canControl && !!meta?.permissions.includes("tasks");
  const canManage = has("accounts") && !!meta?.permissions.includes("accounts");
  const overview = view && (legacy ? since21 : has("overview"));
  const workspace = (canList || canManage) && (legacy ? since22 : has("workspace"));
  const extended = canDispatch && (legacy ? since21 : has("extended"));
  const dispatchFields = extended && workspace;
  const files = canList && (legacy ? since21 : has("files"));
  const canAct = (name: string) => canDispatch && taskActions.includes(name) &&
    (legacy ? since21 || basicActions.includes(name) : has(name));
  return {
    canList, canControl, canDispatch, canManage, overview, canView: overview || canManage,
    workspace, extended, dispatchFields, canAct, legacy,
    // Offline and view-only drafts should survive a later connection or grant.
    composer: !meta || workspace && canControl,
    chatAttachments: !meta || workspace && canControl && files,
    canChat: (isNew: boolean, running: boolean, recordOnly: boolean) =>
      workspace && canDispatch && (isNew && !recordOnly || canAct(running && !recordOnly ? "correct" : "message")),
    grantOnDesktop: canControl && (legacy ? since226 : has("grant_tasks")),
    submitTurn: workspace && canDispatch && has("submit_turn") && has("turn_receipts"),
    livePause: canAct("pause") && has("live_pause"),
    chatOptions: workspace && canDispatch && (legacy || has("chat_options")),
    loopMode: workspace && canDispatch && has("loop_mode") && has("chat_options") && has("submit_turn") && has("turn_receipts"),
    collab: workspace && canDispatch && has("chat_options") && has("collab"),
    customSteps: workspace && canDispatch && has("chat_options") && has("custom_steps"),
    reverseSerial: workspace && canDispatch && has("reverse_serial"),
    projectBrowser: workspace && canDispatch && has("project_browser"),
    syncUsage: overview && has("sync_usage"),
    results: canList && (legacy || has("results")),
    files,
    // The dispatch form streams uploads through the workspace bridge.
    uploads: dispatchFields && files,
  };
}

type TurnSupport = Pick<ReturnType<typeof mobileCapabilities>, "submitTurn" | "chatOptions" | "reverseSerial"> & {collab?: boolean; loopMode?: boolean; customSteps?: boolean};
type ChatPayload = {
  selectedAgent: string | null;
  chatOptions?: {mode?: string; reverse?: boolean; selections: object; roles?: object; max_rounds?: number; custom_steps?: object[]};
  [field: string]: unknown;
};

// The raw draft mode must be checked before unsupported controls disappear.
export function chatRequest(support: TurnSupport, mode: string | null, payload: ChatPayload, clientRequestKey: string) {
  const {chatOptions, ...fields} = payload;
  if (mode === "Custom" || chatOptions?.mode === "Custom" || chatOptions?.custom_steps) {
    if (!support.customSteps || !support.chatOptions || chatOptions?.mode !== "Custom" ||
        !chatOptions.custom_steps?.length || fields.selectedAgent !== "All")
      throw Error("当前对话无法按自定义步骤执行，草稿已保留，请重新选择执行方式。");
    return support.submitTurn
      ? {command:"submit_turn", args:{clientRequestKey, turn:payload}}
      : {command:"send_chat_message", args:payload};
  }
  if (mode === "Loop" || mode === "loop" || chatOptions?.mode === "Loop") {
    if (!support.loopMode || !support.submitTurn || !support.chatOptions || !chatOptions?.roles || fields.selectedAgent !== "All")
      throw Error("当前桌面不支持循环，草稿已保留，请重新选择执行方式。");
    return {command:"submit_turn", args:{clientRequestKey, turn:payload}};
  }
  if (mode === "Collab" && !(support.collab && support.chatOptions && chatOptions?.roles)) {
    throw Error("当前对话无法协作，草稿已保留，请重新选择执行方式。");
  }
  if (mode === "ReverseSerial" && !(support.chatOptions && support.reverseSerial)) {
    throw Error("当前桌面不支持反向串行，草稿已保留，请重新选择执行方式。");
  }
  const turn = support.chatOptions && chatOptions && fields.selectedAgent
    ? {...fields, chatOptions: support.reverseSerial ? chatOptions :
        {mode:chatOptions.mode, selections:chatOptions.selections, ...(support.collab && chatOptions.roles && {roles:chatOptions.roles})}}
    : fields;
  return support.submitTurn
    ? {command:"submit_turn", args:{clientRequestKey, turn}}
    : {command:"send_chat_message", args:turn};
}

export function receiptRequest(submitTurn: boolean, clientRequestKey: string) {
  return submitTurn
    ? {command:"get_turn_receipt", args:{clientRequestKey}}
    : {command:"get_snapshot", args:{}};
}

export type DispatchSupport = Pick<ReturnType<typeof mobileCapabilities>, "extended" | "dispatchFields" | "uploads">;

// Older dispatch parsers reject unknown keys. A v2.1 desktop accepts mode
// but not the optional fields introduced in v2.2.
export function dispatchOptions(support: DispatchSupport, form: {
  mode: string; taskId: string; session: string; sessionName: string; checkpoints: string; expectedReturn: string;
}) {
  return {
    ...(support.extended && { mode: form.mode }),
    ...(support.dispatchFields && {
      task_id: form.taskId.trim() || undefined,
      session_name: form.session ? undefined : form.sessionName.trim() || undefined,
      checkpoints: form.checkpoints.trim() || undefined,
      expected_return: form.expectedReturn.trim() || undefined,
    }),
  };
}

export type DispatchTarget = {
  id?: string;
  sessionId?: string;
  task?: string;
  seq: number;
  desktop: string;
};

export function dispatchForDesktop(target: DispatchTarget | undefined, identity: string) {
  return target?.desktop === identity ? target : undefined;
}

export function dispatchOpenMeta(
  receipt: { id?: string; task?: string; session?: string },
  formSession: string,
  submitted: boolean,
): { sessionId?: string; task?: string } {
  return {
    sessionId: receipt.session || (submitted && formSession ? formSession : undefined),
    task: receipt.task || undefined,
  };
}

export type DispatchSnapshotLike = {
  sessions: { id: string; title: string }[];
  live_runs: { task_id: string; session_id: string }[];
  tasks: { task_id: string; session_id?: string | null; target?: { batch?: string } }[];
};

export function resolveDispatchSession(
  target: Pick<DispatchTarget, "id" | "sessionId" | "task">,
  snap?: DispatchSnapshotLike | null,
  lookedUpSessionId?: string,
): string | undefined {
  if (!snap) return undefined;
  const hasSession = (id?: string | null): id is string =>
    Boolean(id && snap.sessions.some((s) => s.id === id));
  // A task number can refer to an older run. Never weaken a receipt to that number.
  if (target.sessionId) return hasSession(target.sessionId) ? target.sessionId : undefined;
  if (target.id) {
    if (hasSession(lookedUpSessionId)) return lookedUpSessionId;
    const byBatch = snap.tasks.find((t) => t.target?.batch === target.id)?.session_id;
    return hasSession(byBatch) ? byBatch : undefined;
  }
  if (target.task) {
    const byLive = snap.live_runs.find((r) => r.task_id === target.task)?.session_id;
    if (hasSession(byLive)) return byLive;
    const byPaused = snap.tasks.find((t) => t.task_id === target.task)?.session_id;
    if (hasSession(byPaused)) return byPaused;
  }
  return undefined;
}

export type DispatchResolveOutcome =
  | { kind: "open"; sessionId: string }
  | { kind: "retry" }
  | { kind: "fallback" };

export async function resolveDispatchedTarget<S extends DispatchSnapshotLike>(options: {
  target: Pick<DispatchTarget, "id" | "sessionId" | "task">;
  cachedSnapshot?: S | null;
  refreshSnapshot: () => Promise<S>;
  lookupBatchSession?: (batchId: string) => Promise<string | undefined>;
}): Promise<{ outcome: DispatchResolveOutcome; snapshot?: S; refreshed: boolean }> {
  const { target, cachedSnapshot, refreshSnapshot, lookupBatchSession } = options;
  let snap: S | null | undefined = cachedSnapshot;
  let refreshed = false;
  try {
    snap = await refreshSnapshot();
    refreshed = true;
  } catch {
    // Keep target for retry if cached snapshot does not contain the new session.
  }
  let lookedUp: string | undefined;
  let lookupFailed = false;
  let sessionId = resolveDispatchSession(target, snap);
  if (!sessionId && target.id && lookupBatchSession) {
    try {
      lookedUp = await lookupBatchSession(target.id);
      sessionId = resolveDispatchSession(target, snap, lookedUp);
    } catch {
      lookupFailed = true;
    }
  }
  if (sessionId) {
    return { outcome: { kind: "open", sessionId }, snapshot: snap ?? undefined, refreshed };
  }
  if (!refreshed || lookupFailed) {
    return { outcome: { kind: "retry" }, snapshot: snap ?? undefined, refreshed };
  }
  return { outcome: { kind: "fallback" }, snapshot: snap ?? undefined, refreshed };
}

export type BatchTarget = { id?: string; revision?: string; expected?: number; live_key?: string };

export type InterruptRequest =
  | { sessionId: string; target: NonNullable<LiveStepRun["target"]> }
  | { sessionId: string; routeKey: string };

export function interruptRequest(session: Session, run: LiveStepRun | undefined,
  batches: SessionBatchItem[]): InterruptRequest {
  if (!run && session.route_key) return {sessionId:session.id, routeKey:session.route_key};
  // Older desktops supply the target on the matching batch, not the live card.
  const old = run && !run.target && batches.find(b => b.status==="running" && b.task===run.task_id &&
    b.runs?.some(s=>s.number===run.step_index) && b.actions?.includes("interrupt"));
  const target = run?.target ?? (old && old.revision && old.expected && old.live_key ?
    {id:old.id, revision:old.revision, expected:old.expected, live_key:old.live_key} : undefined);
  if (!target) throw Error("缺少当前运行步骤的信息，请刷新对话后再试。");
  batchAction(target, "interrupt");
  return {sessionId:session.id, target};
}

export function batchAction(target: BatchTarget | undefined, action: "interrupt" | "pause" | "pauseLive" | "takeover" | "resume",
  selection?: {agent: string; model?: string; effort?: string; extra?: string}) {
  const live = action === "interrupt" || action === "pauseLive";
  if (!target?.id || !target.revision || !Number.isInteger(target.expected) || (target.expected ?? 0) < 1 ||
      live && !target.live_key) {
    throw Error(live ? "缺少当前运行步骤的信息，请刷新对话后再试。" : "缺少任务或步骤信息，请刷新对话后再试。");
  }
  if (action === "takeover" && !selection?.agent) throw Error("请选择接手成员。");
  const details = action === "pauseLive" ? {kind:"running", live_key:target.live_key}
    : action === "interrupt" ? {kind:target.live_key}
    : action === "pause" ? {kind:"queued"} : action === "takeover" ? selection : {};
  return { operation:action === "pauseLive" ? "pause" : action, id:target.id, revision:target.revision,
    payload:JSON.stringify({batch:target.id, expected:target.expected, ...details}) };
}

export type SessionBatchItem = {
  id: string;
  task: string;
  session: string;
  session_id?: string;
  project: string;
  source: string;
  status: string;
  at: number;
  summary?: string;
  note: string;
  delivery?: string;
  batch?: string;
  title?: string;
  mode?: string;
  progress?: [number, number];
  live_key?: string;
  quota?: { checking: boolean; reset?: number; next: number };
  approvals?: { key: string; step: number; agent: string; tool: string; summary: string; detail: string }[];
  runs: {
    number: number;
    agent: string;
    seconds: number;
    approval: boolean;
    model?: string;
    effort?: string;
    events?: { title: string; at: string; duration?: number; status: string }[];
  }[];
  actions?: string[];
  revision?: string;
  expected?: number;
  allowed?: string[];
  original?: {
    agent?: string;
    model?: string;
    effort?: string;
    instruction?: string;
    pending?: boolean;
    requested?: string;
    supplement?: boolean;
  };
  steps?: {
    model?: string;
    requested?: string;
    mapped?: string;
    reported?: string;
    acp_effort?: AcpEffort | null;
    number: number;
    agent: string;
    done: boolean;
    review: boolean;
  }[];
};

type AcpEffort = { sent: string | null; reported: string | null };

export function acpEffortLabel(effort: AcpEffort) {
  const sent = effort.sent ? `ACP 下发 ${effort.sent}` : "ACP 无法传递档位";
  return `${sent} · 实际档位 ${effort.reported || "执行端未提供"}`;
}

export type BatchReport = { id: string; batch: string; label: string };

export function batchReport(
  item: Pick<SessionBatchItem, "id" | "batch"> | undefined,
  access: { results: boolean; files: boolean },
): BatchReport | undefined {
  if (!item?.batch || !access.results) return undefined;
  return { id: item.id, batch: item.batch, label: access.files ? "查看报告与返回文件" : "查看报告" };
}

export function selectSessionBatch(
  batches: SessionBatchItem[],
  sessionId: string | undefined,
  selectedId: string | null,
  canAct: (action: string) => boolean,
) {
  const scoped = sessionId
    ? batches.filter((item) => !item.session_id || item.session_id === sessionId)
    : [];
  const filtered = scoped.map((item) => ({
    ...item,
    actions: item.actions?.filter(canAct),
  }));
  const selected =
    (selectedId ? filtered.find((item) => item.id === selectedId) : undefined) ??
    filtered[0];
  return { batches: filtered, selected };
}

export function shouldReloadHistory(
  history: { id: string; count?: number; edits?: number; loopRevision?: string; error?: string } | null,
  historyId: string | undefined,
  session?: Pick<Session, "id" | "message_count" | "message_edits" | "active_loop">,
): boolean {
  if (!historyId) return false;
  if (!history || history.id !== historyId || history.error) return true;
  return session?.id === historyId && (history.count !== session.message_count ||
    history.edits !== session.message_edits || history.loopRevision !== session.active_loop?.target.revision);
}

export type SavedScrollState = {
  top: number;
  readingHistory: boolean;
};

export function resolveRemountScroll(
  saved: SavedScrollState | undefined,
  metrics: { scrollHeight: number; clientHeight: number },
): { top: number; readingHistory: boolean; toBottom: boolean } {
  const maxTop = Math.max(0, metrics.scrollHeight - metrics.clientHeight);
  if (saved?.readingHistory && maxTop > 0) {
    const clamped = Math.max(0, Math.min(saved.top, maxTop));
    return {
      top: clamped,
      readingHistory: metrics.scrollHeight - clamped - metrics.clientHeight > 64,
      toBottom: false,
    };
  }
  return { top: maxTop, readingHistory: false, toBottom: true };
}
