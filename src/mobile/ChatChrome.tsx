import type { invoke } from "@tauri-apps/api/core";
import {
  ArrowUp, ChartPie, ChevronDown, ChevronLeft, Ellipsis, Folder, ListChecks, Menu,
  MessageCircle, Mic, Monitor, Plus, Search, SlidersHorizontal, Square, SquarePen, Workflow, X,
} from "lucide-react";
import { useLayoutEffect, useRef } from "react";
import { flushSync } from "react-dom";
import type { BatchReport, DispatchTarget, mobileCapabilities } from "./protocol";
import type { ActiveJump, NotificationClickTarget } from "../taskAlerts";

export type Phone = ReturnType<typeof mobileCapabilities> & {
  invoke: typeof invoke;
  ready: boolean; paused: boolean; offline: boolean; status: string; notice?: string;
  refresh: () => Promise<boolean>;
  tasks: boolean; accounts: boolean;
  instanceId?: string;
  receiptScope?: string;
  onControlDisconnect?: (state: { state: string; paired: boolean; retry_after?: number }) => void;
  open: (page: "tasks" | "accounts" | "connection" | BatchReport) => void;
  unread: string[]; target?: ActiveJump; consumed: (seq:number) => void; read: (target:NotificationClickTarget) => void;
  alerts: boolean; notify: (on: boolean) => void;
  dispatched: (info: Pick<DispatchTarget,"id"|"sessionId"|"task">) => void;
  dispatchTarget?: DispatchTarget;
  clearDispatchTarget?: () => void;
  onHealthy?: () => void;
  onSyncLoss?: () => void;
};

const icons = {
  chat: MessageCircle, menu: Menu, back: ChevronLeft, more: Ellipsis, search: Search,
  new: SquarePen, down: ChevronDown, close: X, add: Plus, send: ArrowUp, mic: Mic,
  stop: Square, tasks: ListChecks, steps: Workflow, quota: ChartPie, settings: SlidersHorizontal,
  desktop: Monitor, folder: Folder,
};

// Base UI handles the innermost popup before the window's bubbling listener.
export function isLayerEscape(event: KeyboardEvent) {
  return event.key === "Escape" && !event.defaultPrevented && !event.isComposing &&
    event.keyCode !== 229 && !event.repeat && !document.querySelector(".ui-portal .ui-popup[data-open]");
}

export function PhoneNav({canView, onQuota, onChat}: {
  canView: boolean; onQuota: () => void; onChat?: () => void;
}) {
  return <nav className="phone-nav" aria-label="主导航">
    <button type="button" aria-current={onChat ? undefined : "page"} onClick={onChat}>
      <Icon name="chat"/>对话
    </button>
    <button type="button" disabled={!canView} aria-current={onChat ? "page" : undefined} onClick={onQuota}>
      <Icon name="quota"/>额度
    </button>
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
    const goBack = () => {
      const close = document.querySelector<HTMLButtonElement>(".ui-popup[data-open]:has(.model-options) .ui-close");
      if (close) { close.click(); return true; }
      return backAction?.();
    };
    const pop = () => {
      if (removingEntry) removingEntry=false;
      else if (!history.state?.harnessPanel) flushSync(()=>{goBack()});
      syncHistory();
    };
    const key = (e: KeyboardEvent) => {
      if (isLayerEscape(e) && backAction?.()) e.preventDefault();
    };
    const nativeBack = (event: Event) => {
      if (goBack()) event.preventDefault();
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
      const interactive=target.closest("input,select,textarea,a,pre,table,[contenteditable],dialog,.ui-portal,.ag-pending-strip,.ui-tab-list,.ag-md-table-wrap") ||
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

export function Icon({ name, size = 18 }: { name: keyof typeof icons; size?: number }) {
  const Glyph = icons[name];
  return <Glyph size={size} strokeWidth={1.75} aria-hidden />;
}

export function PhoneBar({phone, title, expanded, settings, menu, toggle, create}:{
  phone: Phone; title: string; expanded: boolean; settings: boolean;
  menu: () => void; toggle: () => void; create: () => void;
}) {
  return <header className="phone-bar">
    <button type="button" className="phone-bar-btn" aria-label="打开侧边栏" onClick={menu}>
      <Icon name="menu"/>
      {!!phone.unread.length && <span className="phone-unread" />}
    </button>
    <button type="button" className="phone-title" onClick={toggle} aria-expanded={expanded}
      aria-label={settings ? "返回对话" : title + (phone.ready ? "，更多选项" : "，连接设置")}>
      <span>{settings ? "返回对话" : title}</span>
      {!settings && <Icon name="down"/>}
    </button>
    {phone.composer && !settings ? (
      <button type="button" className="phone-bar-btn" aria-label="新建对话" onClick={create}><Icon name="new"/></button>
    ) : (
      <span className="phone-bar-spacer" aria-hidden="true" />
    )}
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
    {!phone.workspace && phone.canList && <button onClick={()=>go("tasks")}><Icon name="tasks"/>任务列表
      {!!phone.unread.length && <small>{phone.unread.length} 未读</small>}</button>}
    {phone.accounts && <button onClick={toggleSettings}><Icon name="settings"/>{settings?"返回对话":"设置与账号"}</button>}
    <button onClick={()=>go("connection")}><Icon name="desktop"/>{phone.accounts?"连接与更新":"设置与更新"}<small>{phone.status}</small></button>
  </nav>;
}
