import React, { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { createRoot } from "react-dom/client";
import { version } from "../../package.json";
import "./mobile.css";
import { TaskScreen } from "./TaskScreen";
import { AccountScreen } from "./AccountScreen";

type Action = "refresh" | "scan" | "retry" | "unlink";
export type Connection = {
  state: string; paired: boolean; code?: string; retry_after?: number;
  meta?: { desktop_version: string; instance_id: string; receipt_scope?: string; permissions: string[]; features?: string[] };
};
export const messages: Record<string, string> = {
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
export const permissions: Record<string, string> = { view: "查看", tasks: "任务控制", accounts: "账号调整" };

function ConnectionPage() {
  const [startDispatch,setStartDispatch]=useState(false);
  const [tasks, setTasks] = useState(false);
  const [accounts, setAccounts] = useState(false);
  const [link, setLink] = useState<Connection>({ state: "busy", paired: false });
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
      setLink(next);
      if (next.meta) {
        setLastSync(new Date().toLocaleTimeString());
        backoff.current = 1;
        schedule(15000);
      } else if (next.state === "paired" || next.state === "busy") schedule(300);
      else if (next.state === "offline") {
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
  useEffect(() => {
    if (tasks || accounts) return;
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
  }, [tasks,accounts]);
  const meta = link.meta;
  const supported = meta?.features?.includes("tasks") && meta.permissions.includes("view");
  function exit(next?:Connection) {
    setTasks(false);setAccounts(false);setStartDispatch(false);
    setLink(next ?? {state:"busy", paired:true});
  }
  if (accounts && meta) return <AccountScreen desktop={meta} onExit={exit} onTasks={(updated,dispatch)=>{
    setLink({state:"connected",paired:true,meta:updated});setAccounts(false);setTasks(true);setStartDispatch(dispatch);
  }}/>;
  if (tasks && meta) return <TaskScreen startDispatch={startDispatch} desktop={meta} lastSync={lastSync} onExit={exit}
    onAccounts={updated=>{setLink({state:"connected",paired:true,meta:updated});setTasks(false);setAccounts(true)}} />;
  const canManage=meta?.features?.includes("accounts")&&meta.permissions.includes("accounts");
  return (
    <div className="mobile-shell">
      <header>
        <strong>Harness</strong>
        <span className="status">{meta ? "已连接" : link.paired ? "离线" : "未连接"}</span>
      </header>
      <main id="connect">
        <svg className="devices" viewBox="0 0 224 120" fill="none" aria-hidden="true">
          <circle cx="112" cy="60" r="60" fill="#e6effe" stroke="none" />
          <rect x="9" y="32" width="87" height="56" rx="7" fill="white" />
          <path d="M10 76h85M52 88v10m-16 0h32" />
          <path d="M111 60h37" strokeDasharray="2 7" />
          <rect x="163" y="21" width="48" height="78" rx="9" fill="white" />
          <path d="M182 29h10m-10 62h10" />
        </svg>
        <h1>{meta ? "桌面 " + meta.instance_id.slice(0, 8) : "连接桌面端"}</h1>
        {meta && <p>桌面端 v{meta.desktop_version}<br />{meta.permissions.map(p => permissions[p]).filter(Boolean).join(" · ")}</p>}
        {code && <strong className="check-code">确认码 {code}</strong>}
        <p role="status">{messages[link.state]}</p>
        {link.state !== "incompatible" && <>
          {!meta && <button disabled={busy} onClick={() => run("scan")}>扫码连接</button>}
          {link.paired && !meta && <button disabled={busy} onClick={() => run("retry")}>重新连接</button>}
          {meta && <button disabled={busy} onClick={() => run("unlink")}>解除本机配对</button>}
        </>}
        {meta && !supported && <small>当前桌面版本或权限不支持查看任务。</small>}
        {meta && !canManage && <small>管理账号和模型需要桌面支持并授予账号调整权限。</small>}
        {lastSync && <small>最后同步 {lastSync}</small>}
        <small>Harness Android · v{version}</small>
      </main>
      <nav aria-label="手机导航">
        <a href="#connect" aria-current="page">连接</a>
        <button disabled={!supported || busy} onClick={() => setTasks(true)}>任务</button>
        <button disabled={busy||!supported||!meta?.permissions.includes("tasks")||!meta.features?.includes("task_control")}
          onClick={()=>{setStartDispatch(true);setTasks(true)}}>派发</button>
        <button disabled={busy||!canManage} onClick={()=>setAccounts(true)}>账号</button>
      </nav>
    </div>
  );
}

createRoot(document.getElementById("root")!).render(<ConnectionPage />);
