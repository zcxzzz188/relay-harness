import React, { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { createRoot } from "react-dom/client";
import { version } from "../../package.json";
import "../styles.css";
import "./mobile.css";
import App from "../App";
import { identity as alertIdentity, type ActiveJump, type NotificationClickTarget } from "../taskAlerts";
import { useNotificationClicks } from "../useTaskAlerts";
import { desktopBridge, runSerialized } from "./workspace";
import { TaskScreen } from "./TaskScreen";
import { AccountScreen } from "./AccountScreen";
import { usePhoneBack, usePhoneNavigation, type Phone } from "./ChatChrome";
import { boundedRefresh, dispatchForDesktop, isConnectionLoss, mergeConnection, mobileCapabilities, nextConnectionLoss, type DesktopMeta, type DispatchTarget } from "./protocol";
import { messages, permissions, type Connection } from "./connection";
import { AlertDialog, Switch } from "../ui/primitives";
import type { CanLeave } from "./Control";
// Apply the phone theme after all screen-specific styles.
import "./workspace.css";
import "../ui/tokens.css";
import "../ui/primitives/primitives.css";

type Action = "refresh" | "scan" | "retry" | "disconnect" | "unlink";
type Page = "home" | Parameters<Phone["open"]>[0];

function ConnectionPage() {
  type Alerts = {enabled:boolean; allowed:boolean; unread:string[]; target?:NotificationClickTarget; more:boolean; scope?:string};
  const [alertError,setAlertError]=useState("");
  const [updateError,setUpdateError]=useState("");
  const [unlink,setUnlink]=useState(false);
  const [alerts,setAlerts] = useState<Alerts>();
  const [target,setTarget] = useState<ActiveJump>();
  const currentTarget=useRef(target);
  currentTarget.current=target;
  const [dispatchId,setDispatchId] = useState<string>();
  const alertSequence = useRef(0);
  const [dispatchTarget,setDispatchTarget] = useState<DispatchTarget>();
  const dispatchSeq = useRef(0);
  const canLeaveTask = useRef<CanLeave>(null);
  async function notifications(action = "status", receipt?:NotificationClickTarget) {
    if (document.hidden && action!=="read") return;
    const ticket=++alertSequence.current;
    try {
      const state = await invoke<Alerts>("task_notifications",{action,...receipt});
      if (alertSequence.current===ticket) { setAlertError(""); setAlerts(state); }
      return state;
    } catch { if (alertSequence.current===ticket) setAlertError("通知状态读取失败，请检查系统通知权限。"); }
  }
  const {activeJump:pending,drain,finishJump}=useNotificationClicks(
    async ()=>(await notifications("take"))?.target,()=>setAlertError("通知读取失败，请稍后重试。"));
  function consumed(seq:number) {
    setTarget(prev=>prev?.seq===seq ? undefined : prev);
    finishJump(seq);
  }
  useEffect(() => {
    const check = () => { if (!document.hidden) void drain(); };
    check();
    window.addEventListener("focus",check);
    window.addEventListener("harness-alert-click",check);
    document.addEventListener("visibilitychange",check);
    const timer = window.setInterval(()=>void notifications().then(state=>{if(state?.more) check()}), 2500);
    return () => {
      window.removeEventListener("focus",check);
      window.removeEventListener("harness-alert-click",check);
      document.removeEventListener("visibilitychange",check);
      clearInterval(timer);
    };
  }, []);
  const [page,setPage] = useState<Page>("home");
  const report = typeof page === "object" ? page : undefined;
  usePhoneNavigation();
  usePhoneBack(()=>{if(unlink)setUnlink(false);else exit(); return true}, page==="connection");
  useEffect(()=>{ window.scrollTo(0,0); },[page]);
  const [link, setLink] = useState<Connection>({ state: "busy", paired: false });
  // Keep an unbound draft on the first connection. Never carry a bound
  // conversation, attachment or pending send over to a different desktop.
  const [binding, setBinding] = useState({id:"", epoch:0});
  const meta = link.meta;
  useEffect(()=>{setUnlink(false)},[page,meta?.instance_id]);
  const unread = meta && alerts?.scope===meta.instance_id ? alerts.unread ?? [] : [];
  const identity = meta ? JSON.stringify([meta.instance_id,meta.receipt_scope]) : "";
  if (binding.id !== identity) {
    setBinding({id:identity,epoch:binding.epoch + (binding.id ? 1 : 0)});
    setDispatchTarget(undefined);
    if (report) setPage("home");
  }
  const access=mobileCapabilities(meta);
  const {canList,canControl,canManage,canView,canDispatch,workspace,grantOnDesktop}=access;
  const [busy, setBusy] = useState(false);
  const [offline,setOffline] = useState(false);
  const [checking,setChecking] = useState(false);
  const lossStreak = useRef(0);
  const hasMeta = useRef(false);
  hasMeta.current = !!meta;
  const markHealthy = React.useCallback(() => {
    lossStreak.current = 0;
    setChecking(false);
    setOffline(false);
  }, []);
  const markLoss = React.useCallback(() => {
    if (!hasMeta.current) {
      setChecking(false);
      setOffline(true);
      return;
    }
    const next = nextConnectionLoss(lossStreak.current, true);
    lossStreak.current = next.streak;
    setChecking(false);
    if (next.offline) setOffline(true);
  }, []);
  const bridge=React.useMemo(()=>desktopBridge(exit,markHealthy),[meta?.instance_id,meta?.receipt_scope,markHealthy]);
  useEffect(()=>()=>bridge.close(),[bridge]);
  function updateConnection(next: Connection) {
    const transient=isConnectionLoss(next.state);
    setLink(prev=>mergeConnection(prev,next));
    if (next.state==="busy" || next.state==="limited") return;
    if (transient) {
      markLoss();
      return;
    }
    if (next.meta) {
      markHealthy();
      return;
    }
    lossStreak.current = 0;
    setChecking(false);
    setOffline(false);
  }
  const [lastSync, setLastSync] = useState("");
  const [code, setCode] = useState("");
  const active = useRef(false);
  const statusSequence = useRef(0);
  const timer = useRef<number>();
  const backoff = useRef(1);
  const limitedUntil = useRef(0);
  const live = useRef(true);
  function schedule(delay: number) {
    clearTimeout(timer.current);
    if (live.current && !document.hidden) timer.current = window.setTimeout(() => void run("refresh"), delay);
  }
  async function run(action: Action) {
    if (document.hidden) return;
    if (active.current) {
      if (action==="refresh") schedule(500);
      return;
    }
    if (limitedUntil.current > Date.now()) { schedule(limitedUntil.current - Date.now()); return; }
    clearTimeout(timer.current);
    active.current = true;
    const sequence = statusSequence.current;
    setBusy(true);
    let progress: number | undefined;
    if (action === "scan") {
      setOffline(false);
      setLink(prev => ({ paired: prev.paired, state: "scanning" }));
      progress = window.setInterval(() => {
        if (document.hidden) return;
        const sequence = ++statusSequence.current;
        void invoke<Connection>("connection", { action: "status" }).then(result => {
          if (!progress || document.hidden || sequence !== statusSequence.current) return;
          setCode(result.code ?? "");
          if (result.state !== "pending" && messages[result.state]) setLink(result);
        }).catch(() => {});
      }, 400);
    }
    try {
      const request = invoke<Connection>("connection", { action });
      const next = await (action==="refresh" ? boundedRefresh(request) : request);
      if (!live.current || (action==="refresh" && (document.hidden || sequence!==statusSequence.current))) return;
      // A busy refresh has no desktop identity. Keep the mounted chat until the retry returns.
      if (action==="scan" && next.state==="interrupted" && !next.paired) {
        updateConnection({...next,state:"scan_interrupted"});
        return;
      }
      updateConnection(next);
      if (next.meta) {
        if (!meta) setPage("home");
        setLastSync(new Date().toLocaleTimeString());
        backoff.current = 1;
        schedule(15000);
      } else if (next.state === "paired" || next.state === "busy") schedule(300);
      else if (isConnectionLoss(next.state)) {
        schedule(backoff.current * 1000 + Math.random()*400);
        backoff.current = Math.min(5, backoff.current * 2);
      } else if (next.state === "limited") {
        const delay = (next.retry_after || 60)*1000;
        limitedUntil.current = Date.now()+delay;
        schedule(delay);
      } else if (!next.paired) setLastSync("");
    } catch {
      if(live.current && (action!=="refresh" || (!document.hidden && sequence===statusSequence.current))){
        setChecking(true);
        schedule(2500);
      }
    } finally {
      clearInterval(progress);
      progress = undefined;
      active.current = false;
      setCode("");
      setBusy(false);
    }
  }
  const monitorConnection = page==="connection" || (page==="home" && !workspace);
  useEffect(() => {
    if (!monitorConnection) return;
    live.current = true;
    const resume = () => {
      clearTimeout(timer.current);
      statusSequence.current++;
      setCode("");
      if (!document.hidden) {
        backoff.current=1;
        void run("refresh");
      }
    };
    document.addEventListener("visibilitychange", resume);
    window.addEventListener("online", resume);
    window.addEventListener("harness-network",resume);
    resume();
    return () => {
      live.current = false;
      clearTimeout(timer.current);
      document.removeEventListener("visibilitychange", resume);
      window.removeEventListener("online", resume);
      window.removeEventListener("harness-network",resume);
    };
  }, [monitorConnection]);
  useEffect(() => {
    if (!pending || !meta || busy || target) return;
    if (!canList) return consumed(pending.seq);
    let stale=false;
    void Promise.resolve(canLeaveTask.current?.()).then(allowed=>{
      if(stale)return;
      if(allowed===false)return consumed(pending.seq);
      const clicked=pending.target;
      setTarget(clicked.scope===meta.instance_id ? pending :
        {seq:pending.seq,target:{id:"legacy",legacy:true}});
      setDispatchId(undefined);
      setDispatchTarget(undefined);
      setPage(workspace ? "home" : "tasks");
    });
    return ()=>{stale=true};
  }, [pending,target,meta,busy,canList,workspace]);
  useEffect(()=>{
    // After handoff the workspace owns the deadline and can pause it on loss.
    if (!pending || offline || (workspace && target?.seq===pending.seq)) return;
    const timer=window.setTimeout(()=>{
      consumed(pending.seq);
      setAlertError("暂时无法定位通知，请检查连接，未自动标已读。");
    },90000);
    return ()=>clearTimeout(timer);
  },[pending,offline,workspace,target]);
  function leaveTarget() {
    if (currentTarget.current) consumed(currentTarget.current.seq);
    setDispatchId(undefined);
  }
  function exit(next?:Connection) {
    if (next && !next.meta && !isConnectionLoss(next.state)) {
      bridge.close();
      statusSequence.current++;
    }
    leaveTarget();
    setPage(next ? "connection" : "home");
    if (next) updateConnection(next);
  }
  // The tool pages refresh the same authenticated link. Apply a downgrade
  // to the mounted chat immediately, even while it is hidden behind a tool.
  function updateMeta(updated: DesktopMeta) {
    markHealthy();
    setLink(prev=>prev.meta?.instance_id===updated.instance_id &&
      prev.meta.receipt_scope===updated.receipt_scope ? {...prev,meta:updated} : prev);
  }
  async function refreshPermissions(resuming=false): Promise<boolean | "deferred" | "retry"> {
    if (active.current || document.hidden || limitedUntil.current > Date.now()) return "deferred";
    const sequence = statusSequence.current;
    const stale = () => document.hidden || sequence!==statusSequence.current;
    active.current = true;
    try {
      const next = await runSerialized(async () =>
        stale() ? undefined : boundedRefresh(invoke<Connection>("connection",{action:"refresh"})));
      if (stale() || !next || next.state==="busy") return "deferred";
      if (next.state==="limited") {
        limitedUntil.current=Date.now()+(next.retry_after||60)*1000;
        return "deferred";
      }
      if (next.meta) {
        const updated=next.meta;
        markHealthy();
        setLink(prev=>prev.meta===meta ? next : prev);
        setLastSync(new Date().toLocaleTimeString());
        return updated.instance_id===meta?.instance_id && updated.receipt_scope===meta.receipt_scope &&
          mobileCapabilities(updated).canDispatch;
      }
      if (["revoked","unpaired","unauthorized","forbidden","incompatible","route_missing"].includes(next.state)) exit(next);
      else if (isConnectionLoss(next.state)) {
        // On resume the workspace snapshot already counts this connection loss.
        if (resuming) return "retry";
        markLoss();
      }
    } catch {
      if (stale()) return "deferred";
      if (resuming) return "retry";
      markLoss();
    }
    finally { active.current=false; }
    return false;
  }
  useEffect(()=>{
    if(!workspace || page!=="home") return;
    let stopped=false,timer=0;
    const interval=offline ? 3000 : alerts?.enabled || !canDispatch ? 10000 : 25000;
    async function sync(resuming=false){
      const sequence=statusSequence.current;
      const result=await refreshPermissions(resuming);
      if(stopped || document.hidden || sequence!==statusSequence.current) return;
      // Keep permission refresh behind the authenticated foreground snapshot.
      clearTimeout(timer);
      if(result==="deferred") timer=window.setTimeout(()=>void sync(resuming),Math.max(300,limitedUntil.current-Date.now()));
      else if(result==="retry") timer=window.setTimeout(()=>void sync(false),3000);
      else timer=window.setTimeout(sync,interval);
    }
    const resume=()=>{
      clearTimeout(timer);
      if(document.hidden) statusSequence.current++;
      else timer=window.setTimeout(()=>void sync(true),0);
    };
    document.addEventListener("visibilitychange",resume);
    window.addEventListener("online",resume);
    window.addEventListener("harness-network",resume);
    timer=window.setTimeout(sync,interval);
    return ()=>{stopped=true;clearTimeout(timer);document.removeEventListener("visibilitychange",resume);window.removeEventListener("online",resume); window.removeEventListener("harness-network",resume)};
  },[workspace,page,alerts?.enabled,meta,canDispatch,offline]);
  const status = offline ? "离线 · 重连中" : !meta && checking ? "连接中" : meta ? meta.receipt_scope ? "远程中继 · 在线" : "私网 · 在线"
    : link.state==="disconnected" ? "已断开" : link.state==="busy" || link.state==="paired" ? "连接中" : "未连接";
  const home = <div hidden={page!=="home"}><App key={binding.epoch} phone={{
    invoke:bridge.invoke, paused:page!=="home", ready:workspace, status, offline,
    ...access, refresh:async()=>await refreshPermissions()===true,
    tasks:workspace && canDispatch, accounts:workspace && canManage,
    instanceId:meta?.instance_id,
    receiptScope:meta?.receipt_scope,
    onControlDisconnect:meta?.receipt_scope ? next => {
      if (["revoked","unpaired","incompatible","route_missing","forbidden","unauthorized"].includes(next.state)) exit(next);
      else updateConnection(next);
    } : exit,
    open:next=>{leaveTarget();setPage(next)}, alerts:alerts?.enabled??false,
    dispatched:info=>{
      if (workspace) setDispatchTarget({...info,desktop:identity,seq:++dispatchSeq.current});
      else if (info.id) {leaveTarget();setDispatchId(info.id);setPage("tasks")}
    },
    notice:!meta ? checking ? status : messages[link.state] || status : !workspace ?
      (canDispatch ? "当前电脑仅支持多步骤派发。" : canList || canView ? "可通过侧边栏或底部查看已开放的功能。" : "当前电脑未开放手机功能。") :
      !canControl ? "当前电脑未开放任务控制，可查看会话。" : undefined,
    target:page==="home" && workspace ? target : undefined,consumed,
    dispatchTarget:page==="home" && workspace ? dispatchForDesktop(dispatchTarget,identity) : undefined,
    clearDispatchTarget:()=>setDispatchTarget(undefined),
    onHealthy:markHealthy,
    onSyncLoss:markLoss,
    unread, read:clicked=>void notifications("read",alertIdentity(clicked)),
    notify:on=>void notifications(on?"enable":"disable")}}/></div>;
  // Retain the draft, attachments and scroll position while opening a tool.
  return <>{home}
    {page==="accounts" && meta && <AccountScreen desktop={meta} setMeta={updateMeta} onExit={exit}/>}
    {(page==="tasks" || report) && meta && <TaskScreen key={binding.epoch} canLeave={canLeaveTask}
      target={target} consumed={consumed} dispatchId={dispatchId} report={report}
      read={clicked=>void notifications("read",alertIdentity(clicked))}
      desktop={meta} setMeta={updateMeta} lastSync={lastSync} onExit={exit}/>}
    {page==="connection" &&
    <div className="mobile-shell connection-page">
      <header>
        <button className="return-chat" onClick={()=>exit()}>‹ 返回对话</button>
        <span className="status">{status}</span>
      </header>
      <main id="connect">
        {!meta && <svg className="devices" viewBox="0 0 224 120" fill="none" aria-hidden="true">
          <circle cx="112" cy="60" r="60" fill="var(--accent-tint)" stroke="none" />
          <rect x="9" y="32" width="87" height="56" rx="7" fill="var(--bg-surface)" />
          <path d="M10 76h85M52 88v10m-16 0h32" />
          <path d="M111 60h37" strokeDasharray="2 7" />
          <rect x="163" y="21" width="48" height="78" rx="9" fill="var(--bg-surface)" />
          <path d="M182 29h10m-10 62h10" />
        </svg>}
        <h1>{meta ? "桌面 " + meta.instance_id.slice(0, 8) : "连接桌面端"}</h1>
        {meta && <p>桌面端 v{meta.desktop_version}<br />{meta.permissions.map(p => permissions[p]).filter(Boolean).join(" · ")}</p>}
        {code && <strong className="check-code">确认码 {code}</strong>}
        <p role="status">{offline ? messages.offline : checking ? "未收到连接状态，正在重试。" : messages[link.state]}</p>
        {link.state !== "incompatible" && <>
          {!meta && !link.paired && !checking && !offline && link.state!=="busy" && <p>在电脑「设置 → 手机访问」开启访问，点「配对手机」。扫码后在电脑核对确认码，勾选「任务控制」并批准。</p>}
          {!meta && !checking && !offline && link.state!=="busy" && <button className="tool-button ag-btn-primary" disabled={busy} onClick={() => run("scan")}>扫码连接</button>}
          {link.paired && !meta && <button className="tool-button ag-btn-primary" disabled={busy} onClick={() => run("retry")}>重新连接</button>}
          {meta && <>
            {canControl&&!canDispatch&&<small>{grantOnDesktop ? "在电脑「设置 → 手机访问 → 已配对手机」点「授予任务控制」，返回对话后自动生效。" : "请重新配对并在电脑上勾选「任务控制」。"}</small>}
            <button className="tool-button secondary" disabled={busy} onClick={() => run("disconnect")}>断开连接</button>
            <button className="tool-button secondary" disabled={busy} onClick={()=>setUnlink(true)}>解除本机配对</button>
            {unlink && <AlertDialog open title="解除本机配对？" description="解除后需要重新扫码配对。"
              confirmLabel="解除配对" onOpenChange={setUnlink} onConfirm={()=>void run("unlink")}/>}
          </>}
        </>}
        {meta && !canList && <small>当前桌面能力或权限不支持查看任务。</small>}
        {meta && !canManage && <small>管理账号和模型需要桌面支持并授予账号调整权限。</small>}
        {lastSync && <small>最后同步 {lastSync}</small>}
        {alertError&&<p role="alert">{alertError}</p>}
        {alerts && <div className="connection-settings">
          <label className="settings-switch">任务通知和角标
            <Switch label="任务通知和角标" checked={alerts.enabled}
              onCheckedChange={checked=>void notifications(checked ? "enable" : "disable")} /></label>
          {!alerts.allowed && <small>开启时请允许通知。若未弹窗，请在系统设置中允许任务通知。</small>}
        </div>}
        <small className="connection-version">Harness Android · v{version}
          <button className="tool-button check-update" onClick={() => {
            setUpdateError("");
            void invoke("check_mobile_update").catch(() => setUpdateError("检查更新失败，请稍后重试"));
          }}>检查更新</button>
        </small>
        {updateError&&<p role="alert">{updateError}</p>}
      </main>
    </div>}
  </>;
}

createRoot(document.getElementById("root")!).render(<ConnectionPage />);
