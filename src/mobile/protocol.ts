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

export function interruptedNotice(pairing: boolean) {
  return pairing ? "配对连接中断，请重新生成二维码并扫码。" : "连接中断，正在重新连接。请先核对已提交的操作。";
}

export function mergeConnection<T extends {state:string;paired:boolean;meta?:DesktopMeta}>(prev:T,next:T):T {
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
    chatOptions: workspace && canDispatch && (legacy || has("chat_options")),
    reverseSerial: workspace && canDispatch && has("reverse_serial"),
    projectBrowser: workspace && canDispatch && has("project_browser"),
    syncUsage: overview && has("sync_usage"),
    results: canList && (legacy || has("results")),
    files,
    // The dispatch form streams uploads through the workspace bridge.
    uploads: dispatchFields && files,
  };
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
