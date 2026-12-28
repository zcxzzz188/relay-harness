import type { invoke } from "@tauri-apps/api/core";
import { useLayoutEffect, useRef } from "react";
import { flushSync } from "react-dom";
import type { mobileCapabilities } from "./protocol";

export type Phone = ReturnType<typeof mobileCapabilities> & {
  invoke: typeof invoke;
  ready: boolean; paused: boolean; offline: boolean; status: string; notice?: string;
  refresh: () => Promise<boolean>;
  tasks: boolean; accounts: boolean;
  open: (page: "tasks" | "dispatch" | "accounts" | "connection") => void;
  unread: string[]; target?: string; consumed: () => void; read: (id: string) => void;
  alerts: boolean; notify: (on: boolean) => void;
};

const paths = {
  home: "M21 11.5a9 9 0 0 1-9.4 9 10 10 0 0 1-4.4-1L3 21l1.3-4.5A9 9 0 1 1 21 11.5Z",
  menu: "M3 7h18M3 16h12",
  new: "M13 4H6a3 3 0 0 0-3 3v11a3 3 0 0 0 3 3h11a3 3 0 0 0 3-3v-7M10 14l.8-3.5L19 2.3a1.9 1.9 0 0 1 2.7 2.7l-8.2 8.2L10 14Z",
  down: "m6 9 6 6 6-6",
  close: "m6 6 12 12M6 18 18 6",
  add: "M12 4v16M4 12h16",
  send: "M12 20V4m-7 7 7-7 7 7",
  mic: "M9 5a3 3 0 0 1 6 0v7a3 3 0 0 1-6 0V5ZM5 10v2a7 7 0 0 0 14 0v-2M12 19v3",
  stop: "M6 6h12v12H6z",
  tasks: "M4 4h16v16H4zM8 9h8m-8 5h5",
  steps: "M3 5h5v5H3zM16 14h5v5h-5zM5.5 10v4a2.5 2.5 0 0 0 2.5 2.5h8",
  quota: "M21 13a9 9 0 1 1-10-10v10h10ZM15 3a8 8 0 0 1 6 6h-6z",
  settings: "M3 7h4m4 0h10M3 17h10m4 0h4M7 7a2 2 0 1 0 4 0 2 2 0 0 0-4 0M13 17a2 2 0 1 0 4 0 2 2 0 0 0-4 0",
  desktop: "M3 4h18v13H3zM12 17v4m-4 0h8",
  folder: "M2.5 6a2 2 0 0 1 2-2H9l2 2h8.5a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2h-15a2 2 0 0 1-2-2z",
};

type Tab = "home" | "tasks" | "dispatch" | "accounts";
export function PhoneNav({current, canList, canDispatch, canView, unread, onOpen}: {
  current: Tab; canList: boolean; canDispatch: boolean; canView: boolean;
  unread?: number; onOpen: (page: Tab) => void;
}) {
  function tab(page: Tab, icon: keyof typeof paths, label: string) {
    return <button type="button" aria-current={current===page ? "page" : undefined}
      onClick={()=>onOpen(page)}><Icon name={icon}/>{label}
      {page==="tasks" && !!unread && <span className="phone-count" aria-label={unread+" 条未读"}>{unread>99?"99+":unread}</span>}
    </button>;
  }
  return <nav className="phone-nav" aria-label="主导航">
    {tab("home","home","对话")}
    {canList && tab("tasks","tasks","任务")}
    {canDispatch && tab("dispatch","steps","派发")}
    {canView && tab("accounts","quota","额度")}
  </nav>;
}

// Tauri's Android WebView consumes a history entry on system Back. Keep just
// one while a screen can handle Back, including when a confirmation is cancelled.
let backAction: (()=>boolean) | undefined;
let removingEntry = false;
function syncHistory() {
  if (removingEntry) return;
  if (backAction && !history.state?.harnessPanel) history.pushState({harnessPanel:true}, "");
  else if (!backAction && history.state?.harnessPanel) {
    removingEntry = true;
    history.back();
  }
}

export function usePhoneNavigation() {
  useLayoutEffect(()=>{
    history.scrollRestoration="manual";
    const pop = () => {
      if (removingEntry) removingEntry=false;
      else if (!history.state?.harnessPanel) flushSync(()=>{backAction?.()});
      syncHistory();
    };
    const key = (e: KeyboardEvent) => {
      if (e.key==="Escape" && !e.defaultPrevented && !e.isComposing && backAction?.()) e.preventDefault();
    };
    const nativeBack = (event: Event) => {
      if (backAction?.()) event.preventDefault();
    };
    window.addEventListener("harness-back",nativeBack);
    window.addEventListener("popstate",pop);
    window.addEventListener("keydown",key);
    syncHistory();
    return ()=>{
      window.removeEventListener("harness-back",nativeBack);
      window.removeEventListener("popstate",pop);
      window.removeEventListener("keydown",key);
    };
  },[]);
}

export function useDrawerSwipe(enabled: boolean, open: boolean, toggle: () => void) {
  const start = useRef<React.Touch | null>(null);
  if (!enabled) return {};
  return {
    onTouchStart(e: React.TouchEvent) {
      const point=e.touches[0];
      const target=e.target as Element;
      const interactive=target.closest("input,select,textarea,a,pre,table,[contenteditable],dialog,.ag-pending-strip") ||
        (!open && target.closest("button"));
      start.current=e.touches.length===1 && (open || point.clientX<=64) && !interactive ? point : null;
    },
    onTouchMove(e: React.TouchEvent) {
      const from=start.current;
      if (!from) return;
      const point=e.touches[0];
      if (e.touches.length!==1 || Math.abs(point.clientY-from.clientY)>32) start.current=null;
    },
    onTouchCancel() {start.current=null},
    onTouchEnd(e: React.TouchEvent) {
      const from=start.current, to=e.changedTouches[0];
      start.current=null;
      if (!from || !to || from.identifier!==to.identifier || e.touches.length || !window.getSelection()?.isCollapsed) return;
      const dx=to.clientX-from.clientX, dy=Math.abs(to.clientY-from.clientY);
      if ((open ? -dx : dx)>=60 && dy<=32 && dy*2<Math.abs(dx)) toggle();
    },
  };
}

// Only the visible page registers. Deferring sync lets one page replace another
// without a spurious history traversal during the same React commit.
export function usePhoneBack(handler:()=>boolean, enabled=true) {
  const action=useRef(handler);
  useLayoutEffect(()=>{action.current=handler});
  useLayoutEffect(()=>{
    if (!enabled) return;
    const back=()=>action.current();
    backAction=back;
    queueMicrotask(syncHistory);
    return ()=>{
      if (backAction===back) backAction=undefined;
      queueMicrotask(syncHistory);
    };
  },[enabled]);
}

export function Icon({ name }: {name: keyof typeof paths}) {
  return <svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor"
    strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
    <path d={paths[name]} />
  </svg>;
}

export function PhoneBar({phone, title, expanded, settings, menu, toggle, create}:{
  phone: Phone; title: string; expanded: boolean; settings: boolean;
  menu: () => void; toggle: () => void; create: () => void;
}) {
  return <header className="phone-bar">
    <button aria-label="打开菜单" onClick={menu}><Icon name="menu"/>
      {!!phone.unread.length && <span className="phone-unread" />}</button>
    <button className="phone-title" onClick={toggle} aria-expanded={settings ? undefined : expanded}
      aria-label={settings ? "返回对话" : title + "，模型与状态"}>
      <span>{settings ? "返回对话" : title}</span>
      {!settings && <Icon name="down"/>}
    </button>
    {phone.composer && <button aria-label="新建对话" onClick={create}><Icon name="new"/></button>}
  </header>;
}

export function PhoneLinks({phone, close, settings, toggleSettings}:{
  phone: Phone; close: () => void; settings: boolean; toggleSettings: () => void;
}) {
  function go(page: Parameters<Phone["open"]>[0]) {
    close();
    if (settings) toggleSettings();
    phone.open(page);
  }
  return <nav className="phone-links" aria-label="功能">
    {phone.canList && <button onClick={()=>go("tasks")}><Icon name="tasks"/>任务列表
      {!!phone.unread.length && <small>{phone.unread.length} 未读</small>}</button>}
    {phone.canDispatch && <button onClick={()=>go("dispatch")}><Icon name="steps"/>多步骤派发</button>}
    {phone.canView && <button onClick={()=>go("accounts")}><Icon name="quota"/>剩余额度</button>}
    {phone.accounts && <button onClick={toggleSettings}><Icon name="settings"/>{settings?"返回对话":"设置与账号"}</button>}
    <button onClick={()=>go("connection")}><Icon name="desktop"/>{phone.accounts?"连接与更新":"设置与更新"}<small>{phone.status}</small></button>
  </nav>;
}
