import { useState } from "react";
import { Eye, FileText, Terminal, Wrench } from "lucide-react";
import { MarkdownView } from "./MarkdownView";
import { commandGroupLabel, commandSummary, currentCommand, foldState, thoughtSections } from "./progress";
import type { ProcessEvent, ProcessEventKind, ProcessEventStatus } from "./types";
import { Collapsible } from "./ui/primitives";

function formatDurationMs(ms?: number | null): string {
  if (ms === undefined || ms === null) return "";
  if (ms < 1000) return `${ms}ms`;
  return `${(ms / 1000).toFixed(1)}s`;
}

const processIcons = {
  Command: Terminal, FileOp: FileText, ToolCall: Wrench, Watchdog: Eye,
};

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
      return "成功";
    case "Error":
      return "失败";
    case "Denied":
      return "已拒绝";
  }
}

export function knownProcessEvent(event: ProcessEvent) {
  return event && processKindLabel(event.kind) && processStatusLabel(event.status);
}

function EventRow({ev, foldKey}: {ev: ProcessEvent; foldKey:string}) {
  const fold = useFold(foldKey);
  if (ev.kind === "Thinking") {
    return <div className="ag-thought"><MarkdownView content={ev.detail || ev.summary_line || ev.title} compact /></div>;
  }
  const label = commandSummary(ev);
  const durText = formatDurationMs(ev.duration_ms);
  const Glyph = processIcons[ev.kind];
  const row = <span className="ag-step-row">
    <Glyph size={16} aria-hidden />
    <span className="ag-step-title">{label}</span>
    {durText && <span className="ag-step-dur">{durText}</span>}
    <span className={"ag-step-status ag-step-" + ev.status}>{processStatusLabel(ev.status)}</span>
  </span>;
  if (ev.kind === "Watchdog") return <div className="ag-step-static">{row}
    {ev.detail && <pre className="ag-step-detail">{ev.detail}</pre>}</div>;
  return <Collapsible className="ag-terminal" trigger={row} {...fold}>
    <pre className="ag-step-detail">{ev.detail || label}</pre>
  </Collapsible>;
}

function useFold(key:string) {
  const [state, setState] = useState(() => foldState(key));
  const current = foldState(key, state);
  if (current !== state) setState(current);
  return {open: current.open, onOpenChange:(next:boolean) => {
    setState({key, open: next});
    try {
      if (next) sessionStorage.setItem(key,"1");
      else sessionStorage.removeItem(key);
    } catch { /* The mounted card still works without browser storage. */ }
  }};
}

function CommandGroup({events, running, foldKey}: {
  events:ProcessEvent[]; running:boolean; foldKey:string;
}) {
  const active = running && currentCommand(events);
  const fold = useFold(active ? foldKey+":running" : foldKey);
  return <Collapsible className="ag-segment" trigger={<span className="ag-timeline-line">
    {active || commandGroupLabel(events)}</span>} {...fold}>
    {events.map(ev => <EventRow key={ev.id} ev={ev} foldKey={foldKey+":"+ev.id}/>)}
  </Collapsible>;
}

export function ProcessTimeline({events, running = false, duration, scope, status}: {
  events: ProcessEvent[]; running?: boolean; duration?: number | null; scope:string; status?:string;
}) {
  const key = "timeline:"+scope;
  const fold = useFold(key);
  if (!events.length && !running && duration == null) return null;
  const state = running ? "正在执行" : status === "failed" ? "执行失败" : status === "stopped" ? "已停止" :
    status === "paused" ? "已暂停" : duration == null ? "执行完成" : "用时";
  const current = running && !fold.open && currentCommand(events);
  const line = <span className="ag-timeline-line">{state}{duration != null && " "+duration+" 秒"}
    {current && " · "+current}</span>;
  if (!events.length) return line;
  return <Collapsible className={running ? "ag-thought-summary" : "ag-history-timeline"}
    {...fold} trigger={line}>
    <div className="ag-step-list">
      {thoughtSections(events).map(section => section.commands
        ? <CommandGroup key={section.id} events={section.events} running={running} foldKey={key+":commands:"+section.id}/>
        : <EventRow key={section.id} ev={section.events[0]} foldKey={key+":"+section.id}/>)}
    </div>
  </Collapsible>;
}
