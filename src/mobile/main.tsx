import React, { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { createRoot } from "react-dom/client";
import { version } from "../../package.json";
import "../styles.css";
import "./mobile.css";
import App from "../App";
import { desktopBridge } from "./workspace";
import { TaskScreen } from "./TaskScreen";
import { AccountScreen } from "./AccountScreen";
import { usePhoneBack, usePhoneNavigation } from "./ChatChrome";
// Apply the phone theme after all screen-specific styles.
import "./workspace.css";

type Action = "refresh" | "scan" | "retry" | "disconnect" | "unlink";
type Page = "home" | "tasks" | "dispatch" | "accounts" | "connection";
export type Connection = {
  state: string; paired: boolean; code?: string; retry_after?: number;
  meta?: { desktop_version: string; instance_id: string; receipt_scope?: string; permissions: string[]; features?: string[] };
};
export const messages: Record<string, string> = {
  disconnected: "已断开，配对已保留。重新连接后恢复同步和通知。",
  unauthorized: "连接授权已过期，请重新连接。", missing: "记录已变化，请刷新重试。",
  oversize: "内容过长，请缩短后再试。",
  unpaired: "在桌面设置中开启手机访问，生成二维码后扫码。",
  paired: "配对成功，正在连接桌面端。", busy: "正在连接…",
  scanning: "请扫码，在桌面核对确认码后批准。",
  relay_connect: "正在连接中继。", desktop_contact: "正在联系桌面。", desktop_verify: "正在验证桌面身份。",
  remote_check: "桌面已收到，请核对两端确认码。", activation: "正在核实授权并激活设备。",
  approval_pending: "确认码已到期，正在核实桌面是否已批准。",
  verify_later: "等待核实。请重新连接，或在桌面核实后重新扫码。",
  desktop_offline: "桌面离线，请确认电脑运行和联网。", route_missing: "连接授权不可用，请在桌面核实。",
  relay_error: "中继连接失败，请检查网络和中继配置。",
  relay_connect_timeout: "连接中继超时，请重试。", desktop_contact_timeout: "联系桌面超时，请重试。",
  desktop_verify_timeout: "验证桌面身份或等待桌面收件超时，请重试。",
  offline: "连接中断，正在重试。请检查桌面和私网连接。",
  camera: "未获相机权限。请允许使用相机后再次扫码。",
  local: "未获局域网访问权限。请在系统设置中允许访问后重试。",
  invalid: "连接信息无效，请使用桌面端生成的配对码。",
  expired: "二维码已过期，请重新生成。", cancelled: "已取消扫码。",
  denied: "配对码无效或桌面拒绝了配对，请重新扫码。",
  interrupted: "配对连接中断，请重新生成二维码并扫码。",
  certificate: "证书校验失败。连接已停止，请在桌面核实后重新配对。",
  forbidden: "没有访问权限，请在桌面核实授权。",
  limited: "请求过于频繁，请稍后再试。",
  revoked: "设备授权已失效，请重新配对。",
  rejected: "桌面未接受请求。", storage: "无法读取或保存设备授权，请重新配对。",
  incompatible: "协议版本不兼容，请升级后再连接。",
  update: "两端版本不同，建议更新至相同版本。",
  unavailable: "原生连接不可用，请在 Android 应用中重试。",
};
// Older phones reject unknown feature names. Keep the v1 handshake compatible.
export function linked(meta?: NonNullable<Connection["meta"]>) {
  const [major,minor] = (meta?.desktop_version || "").split(".").map(Number);
  return !!meta?.permissions.includes("view") && (major>2 || major===2 && minor>=1);
}
export const permissions: Record<string, string> = { view: "查看", tasks: "任务控制", accounts: "账号与设置" };

function ConnectionPage() {
  type Alerts = {enabled:boolean; allowed:boolean; count:number; unread:string[]; target?:string; scope?:string};
  const [alertError,setAlertError]=useState(false);
  const [alerts,setAlerts] = useState<Alerts>();
  const [pending,setPending] = useState<Alerts>();
  const [target,setTarget] = useState<{id:string}>();
  async function notifications(action = "status", id?:string) {
    if (document.hidden) return;
    try {
      const state = await invoke<Alerts>("task_notifications",{action,id,scope:link.meta?.instance_id});
      setAlertError(false);setAlerts(state);
      if (state.target) setPending(state);
    } catch { setAlertError(true); }
  }
  useEffect(() => {
    const check = () => void notifications();
    check();
    window.addEventListener("focus",check);
    document.addEventListener("visibilitychange",check);
    const timer = window.setInterval(check, 2500);
    return () => {
      window.removeEventListener("focus",check);
      document.removeEventListener("visibilitychange",check);
      clearInterval(timer);
    };
  }, []);
  const [page,setPage] = useState<Page>("home");
  usePhoneNavigation();
  usePhoneBack(()=>{exit(); return true}, page==="connection");
  useEffect(()=>{ window.scrollTo(0,0); },[page]);
  const [link, setLink] = useState<Connection>({ state: "busy", paired: false });
  // Keep an unbound draft on the first connection. Never carry a bound
  // conversation, attachment or pending send over to a different desktop.
  const [binding, setBinding] = useState({id:"", epoch:0});
  const meta = link.meta;
  const identity = meta ? JSON.stringify([meta.instance_id,meta.receipt_scope]) : "";
  if (binding.id !== identity) setBinding({id:identity,epoch:binding.epoch + (binding.id ? 1 : 0)});
  const [major,minor,patch]=(meta?.desktop_version||"").split(".").map(Number);
  const full=major>2 || major===2&&minor>=2;
  const grantOnDesktop=major>2 || major===2 && (minor>2 || minor===2 && patch>=6);
  const supported = meta?.features?.includes("tasks") && meta.permissions.includes("view");
  const canManage=meta?.features?.includes("accounts")&&meta.permissions.includes("accounts");
  const canView=linked(meta)||canManage;
  const canDispatch=supported&&meta?.permissions.includes("tasks")&&meta.features?.includes("task_control");
  const workspace=full && !!(supported || canManage);
  const bridge=React.useMemo(()=>desktopBridge(exit),[meta?.instance_id,meta?.receipt_scope]);
  useEffect(()=>()=>bridge.close(),[bridge]);
  const [busy, setBusy] = useState(false);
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
    if (active.current || document.hidden) return;
    if (limitedUntil.current > Date.now()) { schedule(limitedUntil.current - Date.now()); return; }
    clearTimeout(timer.current);
    active.current = true;
    setBusy(true);
    let progress: number | undefined;
    if (action === "scan") {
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
      const next = await invoke<Connection>("connection", { action });
      if (!live.current) return;
      // A busy refresh has no desktop identity. Keep the mounted chat until the retry returns.
      if (action !== "refresh" || next.state !== "busy") setLink(next);
      if (next.meta) {
        if (!meta) setPage("home");
        setLastSync(new Date().toLocaleTimeString());
        backoff.current = 1;
        schedule(15000);
      } else if (next.state === "paired" || next.state === "busy") schedule(300);
      else if (["offline","interrupted","relay_error","desktop_offline","relay_connect_timeout","desktop_contact_timeout","desktop_verify_timeout"].includes(next.state)) {
        schedule(Math.min(30000, backoff.current * 1000 + Math.random()*400));
        backoff.current = Math.min(30, backoff.current * 2);
      } else if (next.state === "limited") {
        const delay = (next.retry_after || 60)*1000;
        limitedUntil.current = Date.now()+delay;
        schedule(delay);
      } else if (!next.paired) setLastSync("");
    } catch {
      setLink(prev => ({ state: "unavailable", paired: prev.paired }));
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
      if (!document.hidden) void run("refresh");
    };
    document.addEventListener("visibilitychange", resume);
    resume();
    return () => {
      live.current = false;
      clearTimeout(timer.current);
      document.removeEventListener("visibilitychange", resume);
    };
  }, [monitorConnection]);
  useEffect(() => {
    if (!pending?.target || !meta || busy) return;
    if (supported && pending.scope === meta.instance_id) {
      setTarget({id:pending.target});
      setPage(full ? "home" : "tasks");
    }
    setPending(undefined);
  }, [pending,meta,busy,supported,full]);
  function exit(next?:Connection) {
    setTarget(undefined);
    setPage(next ? "connection" : "home");
    if (next) setLink(next);
  }
  async function refreshPermissions() {
    if (active.current || document.hidden || limitedUntil.current > Date.now()) return false;
    active.current = true;
    try {
      const next = await invoke<Connection>("connection",{action:"refresh"});
      if (next.state==="limited") limitedUntil.current=Date.now()+(next.retry_after||60)*1000;
      if (next.meta) {
        const updated=next.meta;
        setLink(prev=>prev.meta===meta ? next : prev);
        setLastSync(new Date().toLocaleTimeString());
        return updated.instance_id===meta?.instance_id && updated.receipt_scope===meta.receipt_scope &&
          updated.permissions.includes("tasks") && !!updated.features?.includes("task_control");
      }
      if (["revoked","unpaired","unauthorized","forbidden","incompatible"].includes(next.state)) exit(next);
    } catch { /* Keep the draft during transient network failures. */ }
    finally { active.current=false; }
    return false;
  }
  useEffect(()=>{
    if(!workspace || page!=="home") return;
    let stopped=false,timer=0;
    const interval=alerts?.enabled || !canDispatch ? 5000 : 15000;
    async function sync(){
      await refreshPermissions();
      if(!stopped) timer=window.setTimeout(sync,interval);
    }
    const resume=()=>{if(!document.hidden) void refreshPermissions()};
    document.addEventListener("visibilitychange",resume);
    timer=window.setTimeout(sync,interval);
    return ()=>{stopped=true;clearTimeout(timer);document.removeEventListener("visibilitychange",resume)};
  },[workspace,page,alerts?.enabled,meta,canDispatch]);
  const status = meta ? meta.receipt_scope ? "远程中继 · 在线" : "私网 · 在线"
    : link.state==="busy" ? "连接中" : link.paired ? "离线" : "未连接";
  const home = <div hidden={page!=="home"}><App key={binding.epoch} phone={{
    invoke:bridge.invoke, paused:page!=="home", ready:workspace, status,
    refresh:refreshPermissions, grantOnDesktop,
    tasks:workspace && !!canDispatch, accounts:full && !!canManage,
    canView:!!canView, canList:!!supported, canDispatch:!!canDispatch,
    open:setPage, alerts:alerts?.enabled??false,
    notice:!meta ? messages[link.state] || status : !workspace ? "当前桌面支持任务列表和表单派发，请从菜单进入。" :
      link.state==="update" ? messages.update : undefined,
    target:target?.id,consumed:()=>setTarget(undefined),
    unread:meta && alerts?.scope===meta.instance_id ? alerts.unread??[] : [], read:id=>void notifications("read",id),
    notify:on=>void notifications(on?"enable":"disable")}}/></div>;
  // Retain the draft, attachments and scroll position while opening a tool.
  return <>{home}
    {page==="accounts" && meta && <AccountScreen desktop={meta} onExit={exit} onTasks={(updated,dispatch)=>{
      setLink({state:"connected",paired:true,meta:updated});setPage(dispatch?"dispatch":"tasks");
    }}/>}
    {(page==="tasks" || page==="dispatch") && meta && <TaskScreen target={target} consumed={()=>setTarget(undefined)} unread={alerts?.count}
      startDispatch={page==="dispatch"} desktop={meta} lastSync={lastSync} onExit={exit}
      onAccounts={updated=>{setLink({state:"connected",paired:true,meta:updated});setPage("accounts")}} />}
    {page==="connection" &&
    <div className="mobile-shell">
      <header>
        <button className="return-chat" onClick={()=>exit()}>‹ 返回对话</button>
        <span className="status">{status}</span>
      </header>
      <main id="connect">
        {!meta && <svg className="devices" viewBox="0 0 224 120" fill="none" aria-hidden="true">
          <circle cx="112" cy="60" r="60" fill="#e6effe" stroke="none" />
          <rect x="9" y="32" width="87" height="56" rx="7" fill="white" />
          <path d="M10 76h85M52 88v10m-16 0h32" />
          <path d="M111 60h37" strokeDasharray="2 7" />
          <rect x="163" y="21" width="48" height="78" rx="9" fill="white" />
          <path d="M182 29h10m-10 62h10" />
        </svg>}
        <h1>{meta ? "桌面 " + meta.instance_id.slice(0, 8) : "连接桌面端"}</h1>
        {meta && <p>桌面端 v{meta.desktop_version}<br />{meta.permissions.map(p => permissions[p]).filter(Boolean).join(" · ")}</p>}
        {code && <strong className="check-code">确认码 {code}</strong>}
        <p role="status">{messages[link.state]}</p>
        {link.state !== "incompatible" && <>
          {!meta && !link.paired && <p>在电脑「设置 → 手机访问」开启访问，点「配对手机」。扫码后在电脑核对确认码，勾选「任务控制」并批准。</p>}
          {!meta && <button disabled={busy} onClick={() => run("scan")}>扫码连接</button>}
          {link.paired && !meta && <button disabled={busy} onClick={() => run("retry")}>重新连接</button>}
          {meta && <>
            {!canDispatch&&<small>{grantOnDesktop ? "在电脑「设置 → 手机访问 → 已配对手机」点「授予任务控制」，返回对话后自动生效。" : "请升级电脑端，或重新配对并在电脑上勾选「任务控制」。"}</small>}
            <button className="secondary" disabled={busy} onClick={() => run("disconnect")}>断开连接</button>
            <button className="secondary" disabled={busy} onClick={() => {if(window.confirm("解除后需要重新扫码配对。确定解除？")) void run("unlink")}}>解除本机配对</button>
          </>}
        </>}
        {meta && !supported && <small>当前桌面版本或权限不支持查看任务。</small>}
        {meta && !canManage && <small>管理账号和模型需要桌面支持并授予账号调整权限。</small>}
        {lastSync && <small>最后同步 {lastSync}</small>}
        {alertError&&<p role="alert">通知状态读取失败，请检查系统通知权限。</p>}
        {alerts && <div>
          <label><input type="checkbox" checked={alerts.enabled}
            onChange={e=>void notifications(e.target.checked ? "enable" : "disable")} /> 任务通知和角标</label>
          {!alerts.allowed && <small>开启时请允许通知。若未弹窗，请在系统设置中允许任务通知。</small>}
        </div>}
        <small>Harness Android · v{version}
          <button className="check-update" onClick={() => void invoke("check_mobile_update")
            .catch(() => window.alert("检查更新失败，请稍后重试"))}>检查更新</button>
        </small>
      </main>
    </div>}
  </>;
}

createRoot(document.getElementById("root")!).render(<ConnectionPage />);
