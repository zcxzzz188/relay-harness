import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { jumpQueue, reconcile, type ActiveJump, type NotificationClickTarget, type TaskAlert, type Inbox } from "./taskAlerts";

export function useNotificationClicks(take:()=>Promise<NotificationClickTarget | null | undefined>, failed:(error:unknown)=>void) {
  const [activeJump,setActiveJump]=useState<ActiveJump>();
  const [queue]=useState(()=>jumpQueue(take,setActiveJump,failed));
  return {activeJump,...queue};
}

export function useTaskAlerts(refresh: unknown, approvals: string, mobile = false) {
  const [enabled, setEnabled] = useState(() => localStorage.getItem("task-alerts") !== "off");
  const [unread, setUnread] = useState<TaskAlert[]>([]);
  const tasks = useRef<TaskAlert[]>([]);
  const inbox = useRef<Inbox | null>(null);
  const ready = useRef(false);
  const clicks=useNotificationClicks(()=>invoke<NotificationClickTarget|null>("take_notification_target"),console.error);
  const sequence = useRef(0);
  const applied = useRef(0);
  const enabledRef = useRef(enabled);
  enabledRef.current = enabled;

  function update(rows: TaskAlert[], on: boolean, read: NotificationClickTarget[] = []) {
    if (!ready.current) {
      try { inbox.current = JSON.parse(localStorage.getItem("task-inbox") || "null"); }
      catch { inbox.current = null; }
    }
    tasks.current = rows;
    const {inbox: next, show, clear} = reconcile(inbox.current, rows, on, read);
    const changed = !ready.current || JSON.stringify(next) !== JSON.stringify(inbox.current);
    ready.current = true;
    inbox.current = next;
    if (!changed) return;
    setUnread(rows.filter(t => next.unread.includes(t.id)));
    void invoke("task_notifications", {count: next.unread.length, show, clear}).catch(console.error);
    // A failed persistence write must not strand the next native click.
    try { localStorage.setItem("task-inbox", JSON.stringify(next)); }
    catch (error) { console.error(error); }
  }
  async function refreshAlerts(current:()=>boolean) {
    const ticket=++sequence.current;
    const rows=await invoke<TaskAlert[]>("notification_tasks");
    if (current() && applied.current<ticket) {
      applied.current=ticket;
      update(rows,enabledRef.current);
    }
    return tasks.current;
  }
  useEffect(() => {
    let stale = false;
    if (refresh) void refreshAlerts(()=>!stale).catch(console.error);
    return () => { stale=true; };
  }, [refresh, approvals, enabled]);
  useEffect(() => {
    if (mobile) return;
    if (!refresh) return;
    // Drain after subscribing. A cold-start click can precede both WebView and inbox.
    let stale = false;
    const drain = () => { if (!stale) void clicks.drain(); };
    const stop = listen("harness:open-task", drain);
    void stop.then(()=>drain()).catch(console.error);
    return () => { stale = true; void stop.then(unlisten => unlisten()); };
  }, [mobile, Boolean(refresh)]);
  function toggle(on: boolean) {
    localStorage.setItem("task-alerts", on ? "on" : "off");
    if (ready.current) update(tasks.current, on);
    setEnabled(on);
  }
  function readSession(session: string) {
    if (ready.current) update(tasks.current, enabled, unread.filter(t => t.session === session));
  }
  function readAlert(target: NotificationClickTarget) {
    if (ready.current) update(tasks.current, enabledRef.current, [target]);
  }
  const currentAlert=(id:string)=>tasks.current.find(t=>t.id===id);
  return {enabled, toggle, unread, readSession, readAlert, refreshAlerts, currentAlert, ...clicks};
}
