export type TaskAlert = {
  id: string; kind: string; token: string; session: string; task: string;
  title?: string; body?: string;
  pause?: { batch: string; step: number; revision: string };
  message?: string | null; request?: string | null;
};

export function revealAlert(target: TaskAlert, nodes: HTMLElement[]) {
  const match = nodes.find(({dataset}) => {
    if (target.kind === "approval") return target.request && dataset.alertRequest === target.request;
    if (target.kind === "takeover") return dataset.alertPaused === target.task &&
      (!target.pause || (dataset.alertBatch === target.pause.batch && dataset.alertRevision === target.pause.revision &&
        dataset.alertStep === String(target.pause.step)));
    return target.message && dataset.alertMessage === target.message;
  });
  if (!match) return false;
  match.classList?.remove("ag-alert-focus");
  void match.offsetWidth;
  match.classList?.add("ag-alert-focus");
  match.scrollIntoView({block:"center", behavior:"instant"});
  return true;
}
export type Inbox = { seen: Record<string,string>; unread: string[] };
export const titles: Record<string,string> = {
  completed:"任务完成", failed:"任务失败", partial:"部分步骤失败", rejected:"待补邮件 · 尚未执行",
  interrupted:"任务中断", approval:"需要确认", takeover:"等待接手", delivery:"回信失败"
};

export function reconcile(previous: Inbox | null, tasks: TaskAlert[], enabled: boolean, read: string[] = []) {
  const seen: Record<string,string> = {};
  const unread: string[] = [];
  const show: [string,string,string][] = [];
  const pending = new Set(previous?.unread);
  for (const t of tasks) {
    const key = t.kind + "/" + t.token;
    seen[t.id] = key;
    if (!enabled || read.includes(t.id)) continue;
    // First launch seeds history silently, but retain outstanding action requests.
    const fresh = previous ? previous.seen[t.id] !== key : ["approval","takeover","rejected"].includes(t.kind);
    if (fresh) show.push([t.id, t.title || "新对话", t.body || titles[t.kind]]);
    if (fresh || pending.has(t.id)) unread.push(t.id);
  }
  const clear = [...pending].filter(id => !unread.includes(id));
  return { inbox: {seen, unread}, show, clear };
}
