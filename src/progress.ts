import type { ActiveLoop, LoopAction, ChatMessage, LiveStepRun, ProcessEvent, Session } from "./types";

export function loopActions(loop: ActiveLoop): [LoopAction, string][] {
  if (loop.queued) return [];
  if (loop.phase==="PausedPendingNextRound") return [["next","确认继续"],["end","取消循环"]];
  if (loop.phase==="PausedUnclearVerdict") {
    const actions: [LoopAction,string][] = [["resume","只重审原产物"]];
    if (loop.current_round < loop.max_rounds) actions.push(["next","带意见继续下一轮"]);
    return [...actions,["end","就此结束"]];
  }
  if (loop.phase==="PausedQuotaWait") return [["end","结束循环"]];
  if (loop.phase==="EvaluatingVerdict") return [["end","结束循环"]];
  const running=loop.phase==="Executing" || loop.phase==="Reviewing";
  return [running ? ["pause","停止（可继续）"] : ["resume","继续本轮"], ["redo","立即重做本轮"], ["end","结束循环"]];
}

// A new desktop supplies display names and aliases. Older desktops send a single title.
export function displayTitle(title?: string, task?: string) {
  const name = title?.trim() || "";
  if (/^(?:更正指令|会话消息) · (?:run_\d+_[0-9a-f]{8}|[TLP]\d+|M\d+(?:-\d+)?)$/.test(name) ||
      task && (name === "更正指令 · " + task || name === "会话消息 · " + task)) return name.split(" · ")[0];
  if (/^会话 [a-f0-9]{12}$/.test(name)) return "历史对话";
  const first = name.split(/\s/, 1)[0];
  if (first && (first === task || /^(?:run_\d+_[0-9a-f]{8}|[TLP]\d+|M\d+(?:-\d+)?)$/.test(first))) {
    return name.slice(first.length).replace(/^\s*·?\s*/, "") || "新对话";
  }
  return name || "新对话";
}

export function matchesSession(session: Session, query: string) {
  return [session.title, ...(session.search_aliases ?? [])].some(value => value.toLowerCase().includes(query.toLowerCase()));
}

// Remove Harness wrappers only. User messages, assistant text and file names stay intact.
export function systemText(text: string, task?: string | null) {
  text = text.replace(/(\[审查结论文件\] (?:已写入|写入) )[^\r\n]*?[\\/]run_\d+_[0-9a-f]{8}[\\/]verdict\.json/g, "$1verdict.json");
  text = text.replace(/会话 [^\s]+ 本地派发任务 (?:run_\d+_[0-9a-f]{8}|[TLP]\d+|M\d+(?:-\d+)?) ->/g, "本地派发 ->");
  if (task) {
    const prefix = "[" + task + "] ";
    if (text.startsWith(prefix)) text = text.slice(prefix.length);
    if (text.startsWith(task + " · ")) text = text.slice(task.length + 3);
    text = text.replaceAll("会话「" + task + "」", "该对话")
      .replaceAll("会话「" + task + " ", "会话「")
      .replaceAll("会话消息 · " + task, "会话消息")
      .replaceAll("更正指令 · " + task, "更正指令")
      .replaceAll("任务 " + task + " ", "任务")
      .replaceAll("任务 " + task + "（", "任务（")
      .replaceAll("[HARNESS] " + task + " ", "[HARNESS] ")
      .replaceAll("基础编号：" + task, "已记录")
      .replaceAll("无法接手已暂停的任务 " + task, "无法接手已暂停的任务")
      .replaceAll("会话：" + task + "\n", "")
      .replaceAll("[" + task + "] ", "");
  }
  return text.replace(/^(\[[\d :.-]+\] )?\[(?:run_\d+_[0-9a-f]{8}|[TLP]\d+|M\d+(?:-\d+)?)\]\s*/gm, "$1")
    .replace(/(手机派发 · (?:会话消息|更正指令)) · (?:run_\d+_[0-9a-f]{8}|[TLP]\d+|M\d+(?:-\d+)?)$/gm, "$1")
    .replace(/在本会话中回应对任务 (?:run_\d+_[0-9a-f]{8}|[TLP]\d+|M\d+(?:-\d+)?) 的(最新更正|后续消息)/g, "在本会话中回应$1")
    .replace(/会话「(?:run_\d+_[0-9a-f]{8}|[TLP]\d+|M\d+(?:-\d+)?)\s+(?:·\s*)?/g, "会话「")
    .replace(/\[HARNESS\]\s+(?:run_\d+_[0-9a-f]{8}|[TLP]\d+|M\d+(?:-\d+)?)\s+(DISPATCH|DONE)\b/g, "[HARNESS] $1")
    .replace(/^(任务编号|任务号)[：:]\s*(?:run_\d+_[0-9a-f]{8}|[TLP]\d+|M\d+(?:-\d+)?)\s*$/gm, "");
}

export function messageText(m: ChatMessage) {
  if (m.sender === "Me") return m.content;
  // The card already renders this decision. Preserve the original in history and logs.
  const review = m.turn_meta?.review;
  if ((m.turn_meta?.mode === "Collab" || m.turn_meta?.mode === "Loop") && review && review.verdict !== "未明确") {
    const body = m.content.trimEnd();
    const start = body.lastIndexOf("\n") + 1;
    try {
      const last = JSON.parse(body.slice(start));
      if (last?.verdict === review.verdict && last.reason === review.reason) {
        return body.slice(0, start).trimEnd();
      }
    } catch { /* Keep a free-form or legacy reply intact. */ }
  }
  return m.sender === "Muse" || m.is_status || m.content.startsWith("任务 " + m.task_id + " 已暂停（等待接手）")
    ? systemText(m.content, m.task_id) : m.content;
}

export function eventLabel(event: ProcessEvent) {
  if (!event.summary_line) return event.title;
  const source = event.thought_source === "OfficialSummary" ? "官方摘要" :
    event.thought_source === "Commentary" ? "进展" : "思考";
  return source + " · " + event.summary_line;
}

export type LiveProgress = [string, { elapsed: number } | { event: ProcessEvent }];

export function applyProgress(runs: LiveStepRun[], [id, change]: LiveProgress): LiveStepRun[] {
  const index = runs.findIndex(run => run.run_id === id);
  if (index < 0) return runs;
  const run = runs[index];
  const next = runs.slice();
  if ("elapsed" in change) {
    next[index] = { ...run, elapsed_secs: change.elapsed };
  } else {
    const events = run.events.slice();
    const pos = events.findIndex(event => event.id === change.event.id);
    events[pos < 0 ? events.length : pos] = change.event;
    next[index] = { ...run, events };
  }
  return next;
}
