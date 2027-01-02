import { ModelPicker } from "../ui/ModelPicker";
import { friendlyModel, effortLabel } from "../modelSettings";
import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { messages, type Connection } from "./connection";
import { isConnectionLoss, mobileCapabilities, nextConnectionLoss, protocolLabel } from "./protocol";
import { Icon, PhoneNav, usePhoneBack } from "./ChatChrome";
import { desktopBridge } from "./workspace";
import { geminiUsageFailure, missingCodexWindows } from "./usageWindows";
import { usageGroupQuotaStatus } from "../quotaWait";
import { QuotaWindow, quotaGroupLabel } from "../CodexAccountsSettings";
import { Collapsible } from "../ui/primitives";

type Desktop = NonNullable<Connection["meta"]>;
type Usage = {
  checked:number; updated:number|null; fresh:boolean; failed:boolean; reason?:string;
  windows:{group:string;window:string;used:number|null;remaining:number|null;reset:number|null;disabled:boolean}[];
};
type Account = {id:string;enabled:boolean;status:string;reset:number|null;usage:Usage|null};
type Settings = {permission:string;poll:number;messages:number;kb:number;percent:number;projects:number;sessions:number;mail:boolean;polling:string};
type Pool = {settings?:Settings;revision:string;accounts:Account[];candidate:string|null;reason:string;gemini:Usage|null};
type Agent = {agent:string;model:string|null;effort:string|null;live:boolean;choices:{model:string;efforts:string[]}[]};
type Models = {revision:string;agents:Agent[]};
type Receipt = {state:string;reason:string};
type Query = {operation:string;id?:string;key?:string;revision?:string;payload?:string};
const statuses:Record<string,string>={available:"可用",not_logged_in:"未登录",exhausted:"额度耗尽",disabled:"已停用"};
const timestamp=(n:number|null)=>n?new Date(n*1000).toLocaleString():"未知";
const call=<T,>(query:Query)=>invoke<Connection & {page?:{data:T}}>("connection",{action:"tasks",query});

function UsageBars({data,codex=false}:{data:Usage|null;codex?:boolean}) {
  if(!data)return <p>桌面暂无官方用量，剩余额度未知。正在同步，若持续无数据，请核实登录和网络。</p>;
  if (!codex && data.failed) return <div className="usage">
    <p>查询失败，剩余额度未知。{geminiUsageFailure(data)}</p>
    <small>上次查询 {timestamp(data.checked)}</small>
  </div>;
  const reported = data.windows ?? [];
  const missing=codex&&!data.failed?missingCodexWindows(reported):[];
  const groups = new Map<string, Usage["windows"]>();
  for (const w of reported) {
    const rows = groups.get(w.group);
    if (rows) rows.push(w);
    else groups.set(w.group, [w]);
  }
  return <div className="usage">
    {missing.length===2&&!reported.length?<small>上次查询 {timestamp(data.checked)}</small>:
      <small>{data.failed?"查询失败，用量未知。下方仅供参考":data.fresh?"最近更新":"缓存已过期"} · {timestamp(data.updated)}</small>}
    {data.failed&&<small>上次查询 {timestamp(data.checked)}，请在桌面核对网络和服务状态。</small>}
    {!codex&&!reported.length&&<small>官方未返回可用窗口，剩余额度未知</small>}
    {missing.map(message=><small key={message}>{message}</small>)}
    {Array.from(groups, ([group, windows]) => {
      const info = codex ? null : usageGroupQuotaStatus(reported, group, data.failed || !data.fresh);
      return <div key={group} className="usage-group">
        {!codex && <div className="task-line">
          <strong>{quotaGroupLabel(group)}</strong>
          {info && <span className="account-state" data-status={info.status}>{statuses[info.status]}</span>}
        </div>}
        {info?.status==="exhausted" && <small>预计恢复 {timestamp(info.resetAt)} · 自动检测恢复后自动继续</small>}
        <div className="usage-windows">
          {windows.map((w,i) => <QuotaWindow key={i} group={group} window={w.window}
            used={w.used} amount={w.remaining} disabled={w.disabled} reset={w.reset ? timestamp(w.reset) : null}
            unknown={codex ? "官方未返回有效用量，剩余额度未知" : undefined} />)}
        </div>
      </div>;
    })}
  </div>;
}

function ModelEditor({item,disabled,save}:{item:Agent;disabled:boolean;save:(model:string,effort:string)=>void}) {
  const [model,setModel]=useState(item.model||"");
  const [effort,setEffort]=useState(item.effort||"");
  const levels=item.choices.find(m=>m.model===model)?.efforts||[];
  return <article>
    <strong>{item.agent}</strong>
    <p>当前 {item.model ? friendlyModel(item.model) : "模型不在可用列表，请回桌面核实"} · {item.effort ? effortLabel(item.effort) : "档位未知"}</p>
    {!item.live&&<small>未取得完整实时能力，显示桌面缓存或默认选项。</small>}
    {!item.choices.length?<p>暂无已确认的模型和档位，请在桌面刷新。</p>:<>
      <ModelPicker label={item.agent+" 默认模型"} models={item.choices.map(m => m.model)}
        model={model} effort={effort} required disabled={disabled}
        efforts={value => item.choices.find(m=>m.model===value)?.efforts ?? []}
        onChange={(value,level) => { setModel(value); setEffort(level); }}/>
      <button className="tool-button ag-btn-primary" disabled={disabled||!levels.includes(effort)||(model===item.model&&effort===item.effort)} onClick={()=>save(model,effort)}>保存 {item.agent} 设置</button>
    </>}
  </article>;
}

export function AccountScreen({desktop,setMeta,onExit}:{desktop:Desktop;setMeta:(meta:Desktop)=>void;onExit:(next?:Connection)=>void}) {
  const meta=desktop;
  const [pool,setPool]=useState<Pool>();
  const [models,setModels]=useState<Models>();
  const [notice,setNotice]=useState("");
  const [usageWarning,setUsageWarning]=useState("");
  const usageRequested = useRef(true);
  const [last,setLast]=useState("");
  const [online,setOnline]=useState<boolean|null>(null);
  const [busy,setBusy]=useState(true);
  const [waiting,setWaiting]=useState(false);
  const [missing,setMissing]=useState("");
  const [confirm,setConfirm]=useState("");
  const scope=desktop.receipt_scope;
  const access=mobileCapabilities(meta);
  const manage=access.canManage;
  const storage="settings."+desktop.instance_id+(scope?"."+scope:"");
  const original=useRef<Query>();
  const active=useRef(false);
  const afterRead=useRef<()=>void>();
  const generation=useRef(0);
  const timer=useRef<number>();
  const backoff=useRef(1);
  const lossStreak=useRef(0);
  const limited=useRef(0);
  const exit=useRef(onExit);
  exit.current=onExit;

  function schedule(delay:number) {
    clearTimeout(timer.current);
    if(!document.hidden)timer.current=window.setTimeout(()=>void sync(),delay);
  }
  function failure(r:Connection) {
    if(r.state==="busy"){schedule(300);return}
    if(desktop.receipt_scope && ["route_missing","unauthorized"].includes(r.state)) return exit.current(r);
    if(["unpaired","revoked","forbidden","incompatible"].includes(r.state)){
      exit.current(r);return;
    }
    if(isConnectionLoss(r.state)) {
      const loss=nextConnectionLoss(lossStreak.current,true);
      lossStreak.current=loss.streak;
      if(loss.offline) {
        setOnline(false);
        setNotice(scope&&r.state==="interrupted"?"连接中断，恢复后将核对回执。":messages[r.state]||"离线，正在重连");
      }
      schedule(Math.max(limited.current-Date.now(),backoff.current*1000+Math.random()*400));
      backoff.current=Math.min(15,backoff.current*2);
      return;
    }
    setOnline(null);setConfirm("");
    if(desktop.receipt_scope) { setPool(undefined);setModels(undefined); }
    if(r.state==="limited")limited.current=Date.now()+(r.retry_after||60)*1000;
    setNotice(messages[r.state]||"暂时无法读取配置，正在重试。");
    schedule(Math.max(limited.current-Date.now(),backoff.current*1000+Math.random()*400));
    backoff.current=Math.min(15,backoff.current*2);
  }
  async function sync(write?:Query, force=false) {
    if(document.hidden)return;
    if(active.current){
      // A tap during the automatic read still requests a live usage query.
      if(force) usageRequested.current=true;
      // Run a tap only after this read verifies access. Never carry it across a failed refresh.
      if(write && online && manage && !busy && !waiting && !afterRead.current){
        setBusy(true);
        afterRead.current=()=>void sync(write);
      }
      return;
    }
    if(limited.current>Date.now()){schedule(limited.current-Date.now());return}
    const n=generation.current;
    const stale=()=>n!==generation.current||document.hidden;
    active.current=true;
    let verified=false;
    clearTimeout(timer.current);
    try {
      let current=access;
      const stored=localStorage.getItem(storage);
      let key:string|null=scope&&stored?.startsWith("{")?JSON.parse(stored).key:stored;
      if(write || force || key) setBusy(true);
      const retry=!!(scope&&write&&write===original.current&&key&&key===missing&&key===write.key);
      if(write&&key&&!retry){schedule(0);return}
      if(write?.key&&!retry){schedule(0);return}
      if(write){
        if(!online||!current.canManage)return;
        key=key||Array.from(crypto.getRandomValues(new Uint8Array(16)),b=>b.toString(16).padStart(2,"0")).join("");
        // Keep only the opaque account ID, agent or provider with the lookup key.
        const target=scope&&write.operation==="usage-refresh"?JSON.parse(write.payload!).provider:write.id;
        localStorage.setItem(storage,scope?JSON.stringify({key,operation:write.operation,target}):key);
        if(scope)original.current={...write,key};
        setWaiting(true);
        setConfirm("");setNotice("正在提交…");
      }else{
        const r=await invoke<Connection>("connection",{action:"refresh"});
        if(stale())return;
        if(!r.meta||r.state==="incompatible")return failure(r);
        current=mobileCapabilities(r.meta);
        if(r.meta.instance_id!==desktop.instance_id||r.meta.receipt_scope!==desktop.receipt_scope||!current.canView){
          return failure({state:"forbidden",paired:true});
        }
        setMeta(r.meta);
      }
      let pending=false;
      if(!current.canManage)key=null;
      if(key){
        const reply=await call<Receipt>(write?{...write,key}:{operation:"receipt",key});
        if(stale())return;
        if(!reply.page){
          if(!write&&reply.state==="missing"){
            pending=true;
            setMissing(key);
            setNotice(scope&&!original.current?"暂未查到回执，手机已无原请求内容。请在桌面核实，手机将继续查询。":
              "暂未查到回执。请核对最新设置，原请求可能仍在途中，手机不会自动重发。");
          }else{
            if(write&&!retry&&(["busy","limited","rejected","oversize","incompatible"].includes(reply.state)||
              scope&&["forbidden","unauthorized"].includes(reply.state))){
              localStorage.removeItem(storage);
              original.current=undefined;
            }
            return failure(reply);
          }
        }else{
          const r=reply.page.data;
          original.current=undefined;
          setMissing("");
          setNotice(r.reason);
          pending=r.state==="accepted";
          if(!pending)localStorage.removeItem(storage);
        }
      }
      // Resuming revalidates the desktop and reads its overview. A separate
      // provider query is only needed on first entry or an explicit refresh.
      if (!key && current.syncUsage && (force || usageRequested.current)) {
        usageRequested.current=false;
        setBusy(true);
        const bridge=desktopBridge(exit.current);
        try {
          await bridge.invoke("sync_usage");
          if(!stale())setUsageWarning("");
        } catch (error) {
          // The usage provider may be unavailable while the desktop is online.
          // Read the overview anyway and let that request confirm connectivity.
          const reason = error instanceof Error ? error.message : "";
          if(!stale()) {
            if (reason.includes("Gemini 官方用量同步失败")) setPool(undefined);
            setUsageWarning(/^(Codex|Gemini|Codex 和 Gemini) 官方用量同步失败/.test(reason)
              ? reason : "实时用量查询失败，下方仅为桌面已有数据。");
          }
        } finally {bridge.close()}
        if(stale())return;
      }
      const a=await call<Pool>({operation:current.overview?"overview":"accounts"});
      if(stale())return;
      if(!a.page)return failure(a);
      setPool(a.page.data);
      // The overview includes the current Gemini status, also after a manual refresh or recovery.
      if (a.page.data.gemini) setUsageWarning(prev =>
        prev.startsWith("Gemini 官方用量同步失败") ? "" :
        prev.startsWith("Codex 和 Gemini 官方用量同步失败") ? "Codex 官方用量同步失败" : prev);
      const m=current.canManage ? await call<Models>({operation:"models"}) : undefined;
      if(stale())return;
      if(m&&!m.page)return failure(m);
      setWaiting(pending);
      setModels(m?.page?.data);
      verified=!write && !key && current.canManage;
      lossStreak.current=0;
      setOnline(true);setLast(new Date().toLocaleTimeString());backoff.current=1;
      if(!key){
        setMissing("");
        const changed=pool&&models&&(pool.revision!==a.page.data.revision||models.revision!==m?.page?.data.revision);
        if(changed)setConfirm("");
        setNotice(changed?"桌面配置已更新，请核对后再操作。":"");
      }
      schedule(!key && current.syncUsage && usageRequested.current ? 0 : pending?3000:15000);
    }catch{
      if(!stale())failure({state:"offline",paired:true});
    }finally{
      active.current=false;
      const submit=afterRead.current;
      afterRead.current=undefined;
      if(!stale() && verified && submit) submit();
      else if(!stale())setBusy(false);
      else if(!document.hidden&&n!==generation.current&&mounted.current)schedule(0);
    }
  }
  const mounted=useRef(false);
  useEffect(()=>{
    mounted.current=true;
    window.scrollTo(0,0);
    const visibility=()=>{
      clearTimeout(timer.current);generation.current++;
      if(!document.hidden){
        backoff.current=1;
        schedule(Math.max(0,limited.current-Date.now()));
      }
    };
    document.addEventListener("visibilitychange",visibility); window.addEventListener("harness-network",visibility);visibility();
    return ()=>{mounted.current=false;generation.current++;clearTimeout(timer.current);document.removeEventListener("visibilitychange",visibility); window.removeEventListener("harness-network",visibility)};
  },[storage]);

  function acknowledgeMissing(){
    if(active.current||!online||!missing)return;
    try{
      if(localStorage.getItem(storage)===missing)localStorage.removeItem(storage);
      setMissing("");
      void sync();
    }catch{failure({state:"offline",paired:true})}
  }
  const blocked=busy||!online||waiting;
  function back() {
    if(confirm) setConfirm("");
    else onExit();
    return true;
  }
  usePhoneBack(back);
  const available=pool?.accounts.filter(a=>a.status==="available").length;
  const refresh=(provider:string)=>void sync({operation:"usage-refresh",payload:JSON.stringify({provider})});
  return <div className={"mobile-shell tasks accounts" + (access.workspace ? " phone-modern" : "")}>
    {access.workspace ? (
      <header className="phone-subbar">
        <button className="return-chat" onClick={back} aria-label="返回对话"><Icon name="back"/></button>
        <strong>剩余额度</strong>
        {online===false ? <span className="phone-conn-pill">离线 · 重连中</span> : last ? <small>读取于 {last}</small> : null}
      </header>
    ) : (
      <header><strong>桌面 {meta.instance_id.slice(0,8)}</strong><span className="status">{online?"已连接":online===false?"离线":busy||!notice?"同步中":"等待同步"}</span>
        <small>{manage?"账号调整":"查看权限"} · 最后同步 {last||"等待同步"}</small></header>
    )}
    <main>
      {!access.workspace && <><button className="tool-button back" onClick={back}>‹ 返回对话</button><h1>电脑额度与设置</h1></>}
      {!manage&&<p>{access.syncUsage ? "打开本页或点同步用量时实时查询。" : "当前桌面仅支持读取已有用量，更新桌面后可实时查询。"}账号调整需在桌面配对时授权。</p>}
      {!pool&&!notice&&<p>正在读取桌面用量…</p>}
      {pool?.settings&&<Collapsible className="account-basics" trigger="桌面基本设置">
        <p>执行权限 · {pool.settings.permission==="AskApproval"?"请求批准":"完全控制"}<br/>
        邮件 · {pool.settings.mail?"已配置":"未配置"} · 每 {pool.settings.poll} 秒轮询<br/>
        {pool.settings.polling}<br/>
        上下文 · {pool.settings.messages} 条 / {pool.settings.kb} KB / {pool.settings.percent}%<br/>
        {pool.settings.projects} 个项目 · {pool.settings.sessions} 个会话</p>
      </Collapsible>}
      {notice&&<div role="status">{notice}</div>}
      {usageWarning&&<div role="status">{usageWarning}</div>}
      {pool?.gemini?.failed && <div role="status">Gemini 官方用量同步失败。{geminiUsageFailure(pool.gemini)}</div>}
      {manage&&missing&&scope&&original.current?.key===missing&&<button className="tool-button" disabled={busy||!online}
        onClick={()=>void sync(original.current)}>已核对配置，按原内容和请求键重试</button>}
      {manage&&missing&&!scope&&<button className="tool-button" disabled={busy||!online} onClick={acknowledgeMissing}>已核对配置，停止查询本次回执</button>}
      {pool&&<>
        <div className="task-line accounts-title"><h2>Codex · {available}/{pool.accounts.length} 可用</h2>
          <button className="tool-button back" disabled={blocked} onClick={()=>manage?refresh("codex"):void sync(undefined,true)}>{manage?"刷新用量":"同步用量"}</button></div>
        <p>下次新会话{pool.candidate?" · "+pool.candidate.slice(0,8):""} · {pool.reason}</p>
        <p className="task-muted">按桌面列表顺序展示。首选为第一个可用账号，候选由桌面实时计算，调整不影响运行中的步骤。</p>
        {!pool.accounts.length&&<p>请在桌面添加并登录账号。</p>}
        {pool.accounts.map((a,i)=>{
          const lastAccount=a.status==="available"&&available===1;
          const confirming=lastAccount&&confirm===pool.revision+a.id;
          const change=(body:object)=>void sync({operation:"account-change",id:a.id,revision:pool.revision,payload:JSON.stringify(body)});
          return <article key={a.id}>
            <div className="task-line"><strong>{i+1}. 账号 {a.id.slice(0,8)}</strong>
              <span className="account-state" data-status={a.status}>{protocolLabel(statuses,a.status) ?? "未知"}</span></div>
            <small>{a.enabled?"已启用":"已停用"}{pool.accounts.find(x=>x.status==="available")?.id===a.id?" · 首选":""}{pool.candidate===a.id?" · 下次候选":""}{a.status==="exhausted"?" · 预计恢复 "+timestamp(a.reset)+" · 自动检测恢复后自动继续":""}</small>
            <UsageBars data={a.usage} codex/>
            {manage&&(confirming?<><p role="alert">这是最后一个可用账号。停用后新的 Codex 步骤将没有可用账号，已运行的步骤不迁移。</p>
              <div className="settings-actions"><button className="tool-button ag-btn-primary" disabled={blocked} onClick={()=>change({enabled:false,confirm_last:true})}>确认停用</button>
              <button className="tool-button" onClick={()=>setConfirm("")}>取消</button></div></>:
              <div className="settings-actions"><button className="tool-button" disabled={blocked||!i} onClick={()=>change({delta:-1})}>上移</button>
                <button className="tool-button" disabled={blocked||i===pool.accounts.length-1} onClick={()=>change({delta:1})}>下移</button>
                <button className="tool-button" disabled={blocked} onClick={()=>lastAccount?setConfirm(pool.revision+a.id):change({enabled:!a.enabled})}>{a.enabled?"停用":"启用"}</button></div>)}
          </article>;
        })}
        <div className="task-line accounts-title"><h2>Gemini · Antigravity</h2>
          <button className="tool-button back" disabled={blocked} onClick={()=>manage?refresh("gemini"):void sync(undefined,true)}>{manage?"刷新用量":"同步用量"}</button></div>
        <article>
          <UsageBars data={pool.gemini}/>
        </article>
      </>}
      {manage&&models&&<>
        <h2 className="accounts-title">默认模型</h2>
        {models.agents.filter(item=>["GPT","Gemini"].includes(item.agent)).map(item=><ModelEditor key={item.agent+models.revision+JSON.stringify(item.choices)}
          item={item} disabled={blocked} save={(model,effort)=>void sync({operation:"model-change",id:item.agent,revision:models.revision,payload:JSON.stringify({model,effort})})}/>)}
      </>}
    </main>
    <PhoneNav canView onChat={back} onQuota={()=>void sync(undefined,true)}/>
  </div>;
}
