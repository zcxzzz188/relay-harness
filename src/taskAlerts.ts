import { WorkspacePaused } from "./mobile/protocol.ts";

export type NotificationClickTarget = {
  id: string; kind?: string; token?: string; scope?: string; legacy?: boolean;
  pause?: { batch: string; step: number; revision: string } | null;
  message?: string | null; request?: string | null;
};
export type TaskAlert = NotificationClickTarget & {
  kind: string; token: string; session: string; task: string;
  title?: string; body?: string;
};
export type ActiveJump = {seq: number; target: NotificationClickTarget};

export function jumpReady(hasSnapshot:boolean, phone?:{ready:boolean;paused:boolean;offline:boolean}) {
  return hasSnapshot && (!phone || (phone.ready && !phone.paused && !phone.offline));
}

// Resume and click handlers share only an outstanding read on this connection.
// Never cache a completed snapshot across clicks or the post-history check.
export function shareSnapshot<T>(read:(args?:Record<string,unknown>)=>Promise<T>) {
  let pending:Promise<T> | undefined;
  return (args?:Record<string,unknown>) => pending ??= read(args).finally(()=>{ pending=undefined; });
}

export function waitForJumpSync(error:unknown, onSyncLoss?:()=>void) {
  if (error instanceof WorkspacePaused) return true;
  if ((error as {connectionLoss?:boolean})?.connectionLoss !== true) return false;
  onSyncLoss?.();
  return true;
}

// Only the fields that identify the event travel back with its read receipt.
export function identity(t: NotificationClickTarget, scope = t.scope): NotificationClickTarget {
  const {id,kind,token,pause,request,message} = t;
  return {id,kind,token,scope,legacy:t.legacy,
    ...(kind==="takeover" ? {pause} : kind==="approval" ? {request} : {message})};
}

export function complete(t: NotificationClickTarget) {
  if (t.legacy || !t.id || t.id==="legacy" || !t.kind || !t.token ||
    !Object.prototype.hasOwnProperty.call(titles,t.kind)) return false;
  if (t.kind==="takeover") return !!t.pause?.batch && !!t.pause.revision &&
    Number.isSafeInteger(t.pause.step) && t.pause.step > 0;
  return t.kind==="approval" ? !!t.request : !!t.message;
}

export function sameTarget(clicked: NotificationClickTarget, latest?: NotificationClickTarget | null) {
  if (!latest || !complete(clicked) || !complete(latest) || clicked.scope !== latest.scope ||
      clicked.id !== latest.id || clicked.token !== latest.token || clicked.kind !== latest.kind) return false;
  if (clicked.kind==="takeover") return clicked.pause!.batch===latest.pause!.batch &&
    clicked.pause!.step===latest.pause!.step && clicked.pause!.revision===latest.pause!.revision;
  return clicked.kind==="approval" ? clicked.request===latest.request : clicked.message===latest.message;
}

export function matchesAlert(clicked: NotificationClickTarget, session: string,
  row: TaskAlert | undefined, scope?: string) {
  return !!row && row.session===session && sameTarget(clicked,identity(row,scope));
}

export type AlertLookup = TaskAlert | {deleted:true} | null;
export function resolveAlertClick(clicked: NotificationClickTarget, sessions: {id:string}[],
  row: AlertLookup, scope?: string, session?: string): TaskAlert | "deleted" | "stale" {
  if (!complete(clicked) || clicked.scope!==scope) return "stale";
  if (!sessions.length || (row && "deleted" in row)) return "deleted";
  const sid=session ?? row?.session;
  if (sid && !sessions.some(s=>s.id===sid)) return "deleted";
  return row && sid && matchesAlert(clicked,sid,row,scope) ? row : "stale";
}

export function matchesDetail(clicked: NotificationClickTarget,
  desktop: {instance_id:string; alerts?:string[][] | null;
    alert_targets?:Record<string,{b?:string;s?:number;r?:string}>},
  detail: {id:string; status:string; batch?:string; expected?:number; revision?:string}) {
  const version=desktop.alert_targets?.[clicked.id];
  return complete(clicked) && clicked.kind==="takeover" && clicked.scope===desktop.instance_id &&
    !!desktop.alerts?.some(([id,kind,token])=>id===clicked.id && kind===clicked.kind && token===clicked.token) &&
    clicked.id===detail.id && ["paused","quota"].includes(detail.status) &&
    clicked.pause!.batch===detail.batch && clicked.pause!.step===detail.expected &&
    clicked.pause!.revision===detail.revision &&
    (!version || (version.b===detail.batch && version.s===detail.expected && version.r===detail.revision));
}

// The native FIFO owns waiting clicks. Reserve the consumer before awaiting IPC,
// including an event that arrives while an empty take is in flight.
export function jumpQueue(take:()=>Promise<NotificationClickTarget | null | undefined>,
  open:(jump:ActiveJump | undefined)=>void, failed:(error:unknown)=>void) {
  let seq=0, active=0, taking=false, wake=false;
  async function drain() {
    if (active) return;
    if (taking) { wake=true; return; }
    taking=true;
    try {
      do {
        wake=false;
        const target=await take();
        if (target) {
          active=++seq;
          open({seq:active,target});
        }
      } while (wake && !active);
    } catch (error) { failed(error); }
    finally { taking=false; }
  }
  function finishJump(ticket:number) {
    if (!active || active!==ticket) return;
    active=0;
    open(undefined);
    void drain();
  }
  return {drain,finishJump};
}

export type JumpResult = "matched" | "stale" | "deleted" | "unlocatable";
export function seekVisible(check:()=>JumpResult | undefined, finish:(result:JumpResult)=>void,
  frame=requestAnimationFrame, cancel=cancelAnimationFrame) {
  let tries=0, handle=0, done=false;
  // A resumed WebView can commit the DOM before it delivers the first frame.
  // At the deadline apply the same visibility and version check one last time.
  const deadline=setTimeout(()=>end(check() ?? "unlocatable"),1000);
  function stop() { done=true; cancel(handle); clearTimeout(deadline); }
  function end(result:JumpResult) {
    if (done) return;
    stop();
    finish(result);
  }
  function inspect() {
    if (done) return;
    const result=check();
    if (result) end(result);
    else if (++tries>=6) end("unlocatable");
    else handle=frame(inspect);
  }
  handle=frame(inspect);
  return stop;
}

export function visibleNode(node:HTMLElement) {
  return !node.closest?.('[hidden],[aria-hidden="true"]') &&
    (!node.getClientRects || (node.getClientRects().length>0 && getComputedStyle(node).visibility==="visible"));
}

export function focusNode(match:HTMLElement) {
  match.classList?.remove("ag-alert-focus");
  void match.offsetWidth;
  match.classList?.add("ag-alert-focus");
  match.scrollIntoView({block:"center", behavior:"instant"});
}

export function revealAlert(target: TaskAlert, nodes: HTMLElement[]) {
  if (!complete(target)) return false;
  const match = nodes.find(node => {
    const {dataset} = node;
    if (!visibleNode(node)) return false;
    if (target.kind === "approval") return target.request && dataset.alertRequest === target.request;
    if (target.kind === "takeover") return dataset.alertPaused === target.task &&
      dataset.alertBatch === target.pause!.batch && dataset.alertRevision === target.pause!.revision &&
        dataset.alertStep === String(target.pause!.step);
    return target.message && dataset.alertMessage === target.message;
  });
  if (!match) return false;
  focusNode(match);
  return true;
}
export type Inbox = {
  seen: Record<string,string>; unread: string[];
  targets?: Record<string,NotificationClickTarget>;
};
export const titles: Record<string,string> = {
  completed:"点按查看这次答复。", failed:"任务失败", partial:"部分步骤失败", rejected:"待补邮件 · 尚未执行",
  interrupted:"任务中断", approval:"需要确认", takeover:"等待接手", delivery:"回信失败"
};

export function reconcile(previous: Inbox | null, tasks: TaskAlert[], enabled: boolean, read: NotificationClickTarget[] = []) {
  const seen: Record<string,string> = {};
  const targets: Record<string,NotificationClickTarget> = {};
  const unread: string[] = [];
  const show = [];
  const pending = new Set(previous?.unread);
  for (const t of tasks) {
    const key = t.kind + "/" + t.token;
    seen[t.id] = key;
    targets[t.id]=identity(t);
    if (!enabled || read.some(receipt=>sameTarget(receipt,previous?.targets?.[t.id]) && sameTarget(receipt,t))) continue;
    // First launch seeds history silently, but retain outstanding action requests.
    const fresh = previous ? previous.seen[t.id] !== key : ["approval","takeover","rejected"].includes(t.kind);
    if (fresh) show.push({...targets[t.id], title:t.title || "新对话", body:t.body || titles[t.kind]});
    if (fresh || pending.has(t.id)) unread.push(t.id);
  }
  const clear = [...pending].filter(id => !unread.includes(id));
  return { inbox: {seen, unread, targets}, show, clear };
}
