import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { reconcile, type TaskAlert, type Inbox } from "./taskAlerts";

export function useTaskAlerts(refresh: unknown, approvals: string, open: (target: TaskAlert | null) => void, mobile = false) {
  const [enabled, setEnabled] = useState(() => localStorage.getItem("task-alerts") !== "off");
  const [unread, setUnread] = useState<TaskAlert[]>([]);
  const tasks = useRef<TaskAlert[]>([]);
  const inbox = useRef<Inbox | null>(null);
  const ready = useRef(false);
  const handler = useRef(open);
  handler.current = open;

  function update(rows: TaskAlert[], on: boolean, read: string[] = []) {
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
    localStorage.setItem("task-inbox", JSON.stringify(next));
  }
  useEffect(() => {
    let stale = false;
    if (refresh) void invoke<TaskAlert[]>("notification_tasks").then(rows => {
      if (!stale) update(rows, enabled);
    }).catch(console.error);
    return () => { stale = true; };
  }, [refresh, approvals, enabled]);
  useEffect(() => {
    if (mobile) return;
    if (!refresh) return;
    // Drain after subscribing. A cold-start click can precede both WebView and inbox.
    let stale = false;
    const drain = async (payload?: string) => {
      if (stale) return;
      const id = payload || await invoke<string | null>("take_notification_target");
      if (!id) return;
      const rows = await invoke<TaskAlert[]>("notification_tasks");
      handler.current(rows.find(t => t.id === id) ?? null);
    };
    const stop = listen<string | null>("harness:open-task", ({payload}) => {
      void drain(payload || undefined).catch(console.error);
    });
    void stop.then(()=>drain()).catch(console.error);
    return () => { stale = true; void stop.then(unlisten => unlisten()); };
  }, [mobile, Boolean(refresh)]);
  function toggle(on: boolean) {
    localStorage.setItem("task-alerts", on ? "on" : "off");
    if (ready.current) update(tasks.current, on);
    setEnabled(on);
  }
  function readSession(session: string) {
    if (ready.current) update(tasks.current, enabled, unread.filter(t => t.session === session).map(t => t.id));
  }
  function readAlert(target: TaskAlert) {
    if (inbox.current?.seen[target.id] === target.kind + "/" + target.token)
      update(tasks.current, enabled, [target.id]);
  }
  return {enabled, toggle, unread, readSession, readAlert};
}
