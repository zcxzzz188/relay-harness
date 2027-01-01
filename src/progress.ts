import type { ActiveLoop, AgentKind, LoopAction, ChatMessage, ContextUsageSnapshot, LiveStepRun, ProcessEvent, Session } from "./types";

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

export function cleanReply(content: string) {
  // Display only. Leave user messages, code examples and the stored reply intact.
  let fence = "";
  return content.split("\n").map(line => {
    const marker = line.trimStart().match(/^(?:`{3,}|~~~)/)?.[0];
    if (marker) fence = fence ? "" : marker;
    if (fence || marker) return line;
    const field = line.replace(/^[\s#>*•-]+/, "").replaceAll("**","").trim();
    if (/^(?:执行信息|执行端信息|模型与推理强度)[：:]?$/.test(field) ||
        /^(?:(?:本次(?:会话)?)?实际(?:执行)?模型(?:与实际生效档位)?|实际(?:生效)?(?:推理)?(?:档位|强度)|独立性待核实)(?:[：:]|（|$)/.test(field)) return "";
    return line.replace(/(^|[。！？]\s*)(?:[-*•]\s*)?(?:本次(?:会话)?)?实际(?:执行)?模型(?:与|及|和|、)?(?:实际)?(?:生效)?(?:推理)?(?:档位|强度)?[：:\s]*(?:均为|为)?[“「]?执行端未提供[”」]?[。.]?/g, "$1")
      .replace(/(^|[。！？]\s*)本次审查回报模型[：:][^。\n]+档位[：:][^。\n]+。?/g, "$1");
  }).join("\n").trim();
}

function known(value?: string | null) {
  const text = value?.trim();
  return /^(?:unknown|默认|未提供|执行端未提供)$/i.test(text || "") ? "" : text;
}

// Older ACP streams include the entire audit line in the effort field.
function reportedLevel(effort?: string | null) {
  return known(effort?.split("实际档位").pop());
}

export function replyModel(meta: ChatMessage["turn_meta"], sender: ChatMessage["sender"]) {
  const usage = meta?.context_usage;
  const fromProvider = usage && usage.agent === sender && !usage.stale_from_previous_turn &&
    (usage.accuracy === "ExactOfficial" || usage.accuracy === "UsageOnlyNoLimit") &&
    ["codex_rollout","codex_app_server","agy_acp_usage_update"].includes(usage.source);
  return modelLabel(known(meta?.reported_model) || (fromProvider ? usage.model : undefined),
    reportedLevel(meta?.reported_effort) || meta?.mapped);
}

export function modelLabel(model?: string | null, effort?: string | null) {
  const name = known(model)?.replace(/^(gpt|gemini)-(?=\d)/i, "")
    .replace(/-(astra|neon)\b/gi, (_, word:string) => " " + word[0].toUpperCase() + word.slice(1).toLowerCase());
  return [name, reportedLevel(effort)].filter(Boolean).join(" · ");
}

export function messageText(m: ChatMessage) {
  if (m.sender === "Me") return m.content;
  if (m.turn_meta?.review && m.turn_meta.review.verdict !== "未明确") return "";
  const text = cleanReply(m.content);
  return m.sender === "Muse" || m.is_status || text.startsWith("任务 " + m.task_id + " 已暂停（等待接手）")
    ? systemText(text, m.task_id) : text;
}

export function eventLabel(event: ProcessEvent) {
  if (!event.summary_line) return event.title;
  const source = event.thought_source === "OfficialSummary" ? "官方摘要" :
    event.thought_source === "Commentary" ? "进展" : "思考";
  return source + " · " + event.summary_line;
}

export function foldState(key: string, previous?: {key: string; open: boolean}) {
  if (previous?.key === key) return previous;
  try { return {key, open: sessionStorage.getItem(key) === "1"}; }
  catch { return {key, open: false}; }
}

export function thoughtSections(events: ProcessEvent[]) {
  const sections: {id: string; commands: boolean; events: ProcessEvent[]}[] = [];
  for (const event of events) {
    const commands = event.kind !== "Thinking" && event.kind !== "Watchdog";
    const last = sections[sections.length - 1];
    if (commands && last?.commands) last.events.push(event);
    else sections.push({id:event.id, commands, events:[event]});
  }
  return sections;
}

export function commandSummary(event: ProcessEvent) {
  return event.kind === "Command" ? event.title.replace(/^Ran command:?\s*/, "") || "命令" : eventLabel(event);
}

export function currentCommand(events: ProcessEvent[]) {
  for (let i=events.length-1; i>=0; i--) {
    const event = events[i];
    if (event.status === "Running" && event.kind !== "Thinking" && event.kind !== "Watchdog")
      return "正在运行 · " + commandSummary(event);
  }
}

export function commandGroupLabel(events: ProcessEvent[]) {
  const plugins = new Set<string>();
  for (const event of events) {
    if (event.kind !== "ToolCall") continue;
    const name = /^Used (?:mcp__)?([^:\s]+?)(?:__|:|\s|$)/.exec(event.title)?.[1];
    if (name) plugins.add(name);
  }
  const prefix = plugins.size ? "已使用 " + [...plugins].join("、") + " 插件" : "";
  return prefix + "执行了 " + events.length + " 条命令";
}

export type LiveProgress = [string, { elapsed: number } | { event: ProcessEvent } | { context_usage: ContextUsageSnapshot }];

export function applyProgress(runs: LiveStepRun[], [id, change]: LiveProgress): LiveStepRun[] {
  const index = runs.findIndex(run => run.run_id === id);
  if (index < 0 || !change || typeof change !== "object") return runs;
  const run = runs[index];
  const next = runs.slice();
  if ("elapsed" in change) {
    next[index] = { ...run, elapsed_secs: change.elapsed };
  } else if ("context_usage" in change) {
    next[index] = { ...run, context_usage: change.context_usage };
  } else if ("event" in change && change.event) {
    const events = run.events.slice();
    const pos = events.findIndex(event => event.id === change.event.id);
    events[pos < 0 ? events.length : pos] = change.event;
    next[index] = { ...run, events };
  } else return runs;
  return next;
}

export type ContextEntry = {agent: AgentKind; usage?: ContextUsageSnapshot};

export function contextView(allowed: AgentKind[], session: Session | null, messages: ChatMessage[], runs: LiveStepRun[]): ContextEntry[] {
  const agents: AgentKind[] = ["Gpt","Gemini"];
  return agents.filter(agent => allowed.includes(agent)).map(agent => {
    const active = runs.filter(run => run.agent === agent);
    if (active.length) return {agent, usage:active.length === 1 ? active[0].context_usage : undefined};
    // A parallel or review session can have its own window outside the resident map.
    for (let i=messages.length-1; i>=0; i--) {
      const m = messages[i];
      if (m.sender !== agent || m.is_status || m.is_queued || m.turn_meta?.superseded) continue;
      const usage = m.turn_meta?.context_usage;
      if (usage?.isolated) return {agent, usage};
      break;
    }
    const usage = session?.context_usage?.[agent];
    return {agent, usage:usage?.isolated ? undefined : usage};
  });
}

function contextK(tokens: number) {
  if (tokens > 0 && tokens < 100) return "<0.1K";
  return Math.round(tokens / 100) / 10 + "K";
}

export function contextDisplay({agent, usage}: ContextEntry) {
  const unknown = {percent:undefined, detail:"暂无数据"};
  if (!usage || usage.agent !== agent || usage.stale_from_previous_turn || usage.compacted || usage.reason_code) return unknown;
  const {accuracy, source, used_tokens:used, limit_tokens:limit} = usage;
  if (agent === "Gpt" ? !["codex_rollout","codex_app_server"].includes(source) :
      agent !== "Gemini" || source !== "agy_acp_usage_update") return unknown;
  if (used == null || !Number.isSafeInteger(used) || used < 0) return unknown;
  if (accuracy === "UsageOnlyNoLimit") return {percent:undefined, detail:contextK(used) + " / 上限暂无数据"};
  if (accuracy !== "ExactOfficial" || !limit || !Number.isSafeInteger(limit) || limit < 0) return unknown;
  const percent = used * 100 / limit;
  const ratio = percent > 0 && percent < 1 ? "<1%" : Math.floor(percent) + "%";
  return {percent, detail:ratio + " · " + contextK(used) + " / " + contextK(limit)};
}
