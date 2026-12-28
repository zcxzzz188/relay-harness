import { useEffect, useRef, useState, type RefObject } from "react";
import { invoke } from "@tauri-apps/api/core";
import { messages, permissions, type Connection } from "./main";
import { isConnectionLoss, mobileCapabilities, protocolLabel } from "./protocol";
import { PhoneNav, usePhoneBack } from "./ChatChrome";
import "./tasks.css";
import { desktopBridge } from "./workspace";
import { Control, type StepConfig, type Approval } from "./Control";

const labels: Record<string, string> = {
  running:"运行中", queued:"排队", completed:"已完成", paused:"暂停", quota:"额度等待",
  partial:"部分失败", failed:"执行失败", interrupted:"已中断", rejected:"待补邮件 · 尚未执行", unknown:"状态待核实"
};
const mail: Record<string,string> = { sending:"发送中", retry:"等待重试", failed:"发信失败", sent:"已发送" };
type Item = {
  id:string; task:string; session:string; project:string; source:string; status:string; at:number;
  summary?:string; note:string; delivery?:string; batch?:string;
  quota?:{ checking:boolean; reset?:number; next:number };
  approvals?:Approval[];title?:string;mode?:string;progress?:[number,number];live_key?:string;
  runs:{ number:number; agent:string; seconds:number; approval:boolean;model?:string;effort?:string;
    events?:{title:string;at:string;duration?:number;status:string}[] }[];
  actions?:string[]; revision?:string; expected?:number; allowed?:string[]; original?:StepConfig;
  steps?:{model?:string;requested?:string;mapped?:string;reported?:string; number:number; agent:string; done:boolean; review:boolean }[];
};
type List = { items:Item[]; active:boolean; next?:string };
type Results = {
  batch:string; missing:boolean; next?:string;
  result?:{ number:number; agent:string; text:string; verdict?:string };
  files:{ name:string; size:number; key?:string }[];
};
type Page = List | Item | Results;
type Reply = Connection & {page?:{unchanged?:boolean; etag?:string; data?:Page}};
const time = (seconds?:number) => seconds ? new Date(seconds*1000).toLocaleString("zh-CN",{hour12:false}) : "未知";
const filters = {status:"",project:"",task:""};

const eventStatus:Record<string,string>={Running:"进行中",Done:"完成",Error:"失败",Denied:"已拒绝"};
type Chunk={offset:number;total:number;chunk:string;key:string};
function Files({page}:{page:Results}){
  const [notice,setNotice]=useState("");
  const [busy,setBusy]=useState(false);
  const end=useRef(false);
  useEffect(()=>{end.current=false;return ()=>{end.current=true}},[]);
  async function read(file:Results["files"][number]){
    if(!file.key||busy)return;
    let offset=0;
    setBusy(true);
    try{
      do{
        if(document.hidden||end.current)return;
        setNotice("正在读取 "+file.name+" · "+Math.floor(offset*100/Math.max(1,file.size))+"%");
        const reply:Connection & {page?:{data?:Chunk}}=await invoke("connection",{action:"tasks",
          query:{operation:"file",id:page.batch,key:file.key,cursor:String(offset)}});
        if(end.current||document.hidden)return;
        const part:Chunk|undefined=reply.page?.data;
        if(!part) {
          if(reply.state==="busy"){await new Promise(resolve=>setTimeout(resolve,350));continue}
          return setNotice(reply.state==="missing"?"文件已移动、修改或清理，请在桌面核对。":messages[reply.state]||"读取文件失败，请重试。");
        }
        if(part.offset!==offset||part.key!==file.key||part.total!==file.size)throw Error();
        const length=atob(part.chunk).length;
        if((!length&&offset<file.size)||length>file.size-offset)throw Error();
        await invoke("open_return_file",{...part,name:file.name});
        offset+=length;
      }while(offset<file.size);
      setNotice("文件已交给系统阅读应用。");
    }catch{setNotice("无法打开文件，请检查连接、存储空间和阅读应用后重试。")}
    finally{setBusy(false)}
  }
  return <>
    {notice&&<p role="status">{notice}</p>}
    {page.files.map((file,i)=><div className="return-file" key={i}>
      <strong>{file.name}</strong> · {file.size.toLocaleString()} 字节
      {file.key?<button disabled={busy} onClick={()=>void read(file)}>打开文件</button>:<small>此交付记录没有可读取的文件，请在电脑上核对原件。</small>}
    </div>)}
  </>;
}

function TaskLogs({batch,exit}:{batch:string;exit:(state:Connection)=>void}){
  const [logs,setLogs]=useState<string[]>([]);
  const [busy,setBusy]=useState(false);
  async function read(){
    setBusy(true);
    const bridge=desktopBridge(exit);
    try{
      const lines=await bridge.invoke<string[]>("task_logs",{batch});
      setLogs(lines.length?lines:["暂无日志"]);
    }catch(e){setLogs([String(e)])}finally{bridge.close();setBusy(false)}
  }
  return <><button disabled={busy} onClick={()=>void read()}>{busy?"正在读取…":logs.length?"刷新任务日志":"查看任务日志"}</button>
    {logs.length>0&&<pre>{logs.join("\n")}</pre>}</>
}

function Summary({row,canApprove}:{row:Item;canApprove?:boolean}) {
  const status = protocolLabel(labels, row.status) ? row.status : "unknown";
  return <>
    <div className="task-line"><strong>{row.task || "等待分配任务号"}</strong>
      <span className={'phase '+status}>{labels[status]}</span></div>
    {row.title&&<div className="task-title">{row.title}</div>}
    <div>{row.project} · {row.session}</div>
    {row.progress&&row.progress[1]>0&&<div className="completion">
      {row.mode} · 已完成 {row.progress[0]}/{row.progress[1]} 步
      <progress value={row.progress[0]} max={row.progress[1]} aria-label="任务进度"/>
    </div>}
    <div className="task-muted">{row.source} · {row.at ? time(row.at/1000) : "时间未知"}</div>
    {row.runs.map((r,i) => <div className="live-run" key={r.number+"-"+i}>
      <strong>第 {r.number} 步 · {r.agent} · 已用 {Math.floor(r.seconds/60)} 分 {r.seconds%60} 秒</strong>
      {r.approval && <div>{canApprove&&row.approvals?.some(a=>a.step===r.number)?"有权限申请，请在上方处理。":"等待批准，请在任务详情或桌面核对操作。"}</div>}
      {(r.model||r.effort)&&<div>运行配置 · {r.model||"默认模型"} · {r.effort||"默认档位"}</div>}
      {r.events&&<details open><summary>最近过程事件</summary>
        {!r.events.length&&<small>等待执行端返回事件</small>}
        {r.events.map((e,j)=><div className="event" key={j}>
          <span>{e.at} · {protocolLabel(eventStatus,e.status) ?? labels.unknown}{e.duration!=null?" · "+e.duration+" ms":""}</span>
          <div>{e.title}</div>
        </div>)}
      </details>}
    </div>)}
    {row.note && <div>{row.note}</div>}
    {row.quota && <div>{row.quota.checking ? "正在检测额度" : "等待额度恢复"} · 预计恢复 {time(row.quota.reset)}
      <br/>下次检测 {time(row.quota.next)} · 恢复后自动继续</div>}
    {row.delivery && <div>DONE 回信 · {protocolLabel(mail,row.delivery) ?? labels.unknown}</div>}
    {row.summary && <div className="task-summary">{row.summary}</div>}
  </>;
}

type Desktop = NonNullable<Connection["meta"]>;
export function TaskScreen({desktop,setMeta,lastSync,onExit,onAccounts,startDispatch,target,consumed,unread,canLeave}:{
  canLeave:RefObject<(back?:boolean)=>boolean>;
  target?:{id:string}; consumed:()=>void; unread?:number; startDispatch?:boolean;desktop:Desktop;
  lastSync:string; setMeta:(meta:Desktop)=>void; onExit:(next?:Connection)=>void;onAccounts:()=>void}) {
  const [dispatch,setDispatch]=useState(!!startDispatch);
  const meta=desktop;
  const [filter,setFilter]=useState(filters);
  const [draft,setDraft]=useState(filters);
  const [id,setId]=useState(target?.id || "");
  const [batch,setBatch]=useState("");
  const [pages,setPages]=useState([""]);
  const [listPages,setListPages]=useState([""]);
  const [data,setData]=useState<Page>();
  const [last,setLast]=useState(lastSync);
  const [notice,setNotice]=useState("");
  const [online,setOnline]=useState<boolean | null>(null);
  const [retry,setRetry]=useState(0);
  const limited=useRef(0);
  const exit=useRef(onExit);
  exit.current=onExit;
  const controlFailure=useRef<(reply:Connection)=>void>(onExit);
  const cursors=id ? pages : listPages;
  const cursor=cursors[cursors.length-1];
  const setCursors=id ? setPages : setListPages;
  useEffect(()=>{window.scrollTo(0,0)},[]);
  useEffect(()=>{
    if (!target) return;
    navigate(target.id);
    setRetry(v=>v+1);
    consumed();
  },[target]);
  useEffect(()=>{
    if (data && "status" in data && !dispatch && !batch && data.id===id) {
      void invoke("task_notifications", {action:"read",scope:desktop.instance_id,id}).catch(()=>{});
    }
  },[data,dispatch,batch,id,desktop.instance_id]);
  useEffect(()=>{
    let ended=false, generation=0, timer:number|undefined, backoff=1, etag="", check=!!desktop.receipt_scope;
    setData(undefined);
    const schedule=(delay:number)=>{
      clearTimeout(timer);
      if (!ended && !document.hidden) timer=window.setTimeout(refresh,delay);
    };
    const stale=(n:number)=>ended || document.hidden || generation!==n;
    function failure(reply:Connection) {
      if (reply.state==="busy") return schedule(300);
      if(desktop.receipt_scope) {
        setData(undefined);etag="";check=true;
        if(["route_missing","forbidden","unauthorized"].includes(reply.state)) return exit.current(reply);
      }
      if (reply.state==="revoked" || reply.state==="unpaired" || reply.state==="incompatible" || !reply.paired)
        return exit.current(reply);
      setOnline(isConnectionLoss(reply.state) ? false : null);
      setNotice(reply.state==="missing" ? "记录或分页已变化，请返回列表刷新。" :
        desktop.receipt_scope&&reply.state==="interrupted" ? "连接中断，恢复后将核对回执。" : messages[reply.state] || "读取失败");
      if (reply.state==="limited") {
        limited.current=Date.now()+(reply.retry_after || 60)*1000;
        schedule(limited.current-Date.now());
      } else if (isConnectionLoss(reply.state)) {
        check=true;
        schedule(Math.min(30000,backoff*1000+Math.random()*400));
        backoff=Math.min(30,backoff*2);
      } else { setData(undefined); etag=""; }
    }
    controlFailure.current=reply=>{
      if(ended)return;
      generation++;
      clearTimeout(timer);
      failure(reply);
    };
    async function refresh() {
      const n=generation;
      if(stale(n)) return;
      if(limited.current>Date.now()) return schedule(limited.current-Date.now());
      try {
        if(check) {
          const link=await invoke<Connection>("connection",{action:"refresh"});
          if(stale(n)) return;
          if(!link.meta) return failure(link);
          const next=mobileCapabilities(link.meta);
          if(link.meta.instance_id!==desktop.instance_id || link.meta.receipt_scope!==desktop.receipt_scope || !next.canList)
            return exit.current(link);
          setMeta(link.meta);
          if(batch&&!next.results) return navigate(id);
          check=false;
        }
        const query={...(id?filters:filter),id,batch,cursor,etag};
        const reply=await invoke<Reply>("connection",{action:"tasks",query});
        if(stale(n)) return;
        if(!reply.page) return failure(reply);
        const page=reply.page.data;
        if(page) {
          const matches = batch ? "files" in page && page.batch===batch :
            id ? "status" in page && page.id===id : "items" in page;
          if(!matches) return failure({state:"invalid",paired:true});
          setData(page);
          etag=reply.page.etag || "";
          active="items" in page ? page.active : "status" in page && ["running","queued","quota"].includes(page.status);
        } else if(!reply.page.unchanged || !etag) return failure({state:"invalid",paired:true});
        setLast(new Date().toLocaleString("zh-CN",{hour12:false}));
        setNotice("");
        setOnline(true);
        backoff=1;
        // Revalidate permission even when a single result page is left open.
        check=true;
        schedule(active?3000:15000);
      } catch {
        if(!stale(n)) failure({state:"offline",paired:true});
      }
    }
    let active=false;
    const visibility=()=>{
      generation++;
      clearTimeout(timer);
      check=true;
      if(document.hidden) {
        setOnline(null);
        if(batch||desktop.receipt_scope) {setData(undefined);etag="";}
      } else void refresh();
    };
    document.addEventListener("visibilitychange",visibility);
    void refresh();
    return ()=>{ ended=true;clearTimeout(timer);document.removeEventListener("visibilitychange",visibility); };
  },[desktop.instance_id,desktop.receipt_scope,id,batch,filter,cursor,retry]);

  function navigate(next:string,result="") {
    setDispatch(false);setData(undefined);setNotice("");setId(next);setBatch(result);setPages([""]);
    window.scrollTo(0,0);
  }
  const access=mobileCapabilities(meta);
  const canWrite=online===true&&access.canDispatch;
  const canView=access.canView;
  const detail=!dispatch&&data&&"status" in data ? {...data,actions:data.actions?.filter(access.canAct)} : undefined;
  function back() {
    if(canLeave.current?.(true)!==false){
      if(id) navigate(batch?id:"");
      else onExit();
    }
    return true;
  }
  usePhoneBack(back);
  const next=data && "next" in data ? data.next : null;
  return <div className="mobile-shell tasks">
    <header><strong>桌面 {meta.instance_id.slice(0,8)}</strong><span className="status">{online===null?notice?"等待同步":"同步中":online?"已连接":"离线"}</span>
      <small>{meta.permissions.map(p=>permissions[p]).join(" · ")} · 最后同步 {last || "等待同步"}</small>
    </header>
    <main>
      {id && <button className="back" onClick={()=>{if(canLeave.current?.()!==false) navigate(batch?id:"")}}>‹ 返回{batch?"详情":"列表"}</button>}
      <h1>{dispatch?"派发":batch?"步骤结果":id?"任务详情":"任务"}</h1>
      {online!==null&&!canWrite&&!batch&&<p>{!online?"离线时不可提交操作。":!access.canControl?"当前电脑仅支持查看任务。":access.grantOnDesktop?
        "在电脑「设置 → 手机访问 → 已配对手机」授予任务控制，返回对话即可刷新权限。":"重新配对并在电脑上勾选任务控制。"}</p>}
      <Control canLeave={canLeave} support={access} instance={desktop.instance_id} scope={desktop.receipt_scope} enabled={canWrite} dispatch={dispatch} target={detail}
        detailId={batch ? "" : id}
        open={navigate} refresh={()=>setRetry(v=>v+1)} disconnect={desktop.receipt_scope?r=>controlFailure.current(r):onExit}/>
      {dispatch&&notice&&<div role="status">{notice} <button onClick={()=>setRetry(retry+1)}>重试</button></div>}
      {!dispatch&&<>
      {!id && <form onSubmit={e=>{e.preventDefault();setListPages([""]);setFilter({...draft});}}>
        <input placeholder="项目名称" aria-label="项目名称" maxLength={96} value={draft.project} onChange={e=>setDraft({...draft,project:e.target.value})}/>
        <input placeholder="任务号" aria-label="任务号" maxLength={96} value={draft.task} onChange={e=>setDraft({...draft,task:e.target.value})}/>
        <select aria-label="任务状态" value={draft.status} onChange={e=>setDraft({...draft,status:e.target.value})}>
          <option value="">全部状态</option>{Object.entries(labels).map(([k,v])=><option key={k} value={k}>{v}</option>)}</select>
        <button>筛选</button>
      </form>}
      {notice && <div role="status">{notice} <button onClick={()=>setRetry(retry+1)}>重试</button></div>}
      {!data && !notice && <p>正在读取…</p>}
      {data && "items" in data && <>
        {!data.items.length && <p>暂无符合条件的任务</p>}
        {data.items.map(row=><button className="task-card" key={row.id} onClick={()=>navigate(row.id)}><Summary row={row}/></button>)}
      </>}
      {data && "status" in data && <article>
        <Summary row={data} canApprove={canWrite&&detail?.actions?.includes("approval")}/>
        {data.batch ? <>
          <h2>批次 {data.batch.slice(0,10)}</h2>
          {data.steps?.map(s=><div key={s.number}><div className="task-line">
            <span>第 {s.number} 步 · {s.agent}{s.review?" · 审查":""}</span><span>{s.done?"已完成":"未完成"}</span></div>
            <div className="task-muted">请求模型 {s.model||"默认"} · 请求档位 {s.requested||"默认"} · 映射 {s.mapped||"未提供"}<br/>
              实际模型 {s.reported||"执行端未提供"} · 实际档位 执行端未提供</div></div>)}
          {access.workspace&&<TaskLogs key={data.batch} batch={data.batch} exit={onExit}/>}
          {access.results&&<button onClick={()=>{if(canLeave.current?.()!==false) navigate(id,data.batch)}}>{access.files?"查看报告与返回文件":"查看报告"}</button>}
        </> : data.status==="rejected" && data.source==="邮件" && data.note ? null : <p>{data.status==="queued" || data.status==="running"?"等待绑定执行批次":"旧记录缺少可靠关联，请回桌面查看。"}</p>}
      </article>}
      {data && "files" in data && <article>
        <div className="task-muted">批次 {data.batch.slice(0,10)}</div>
        {data.missing && <p>暂无可核对的完整结果，请回桌面查看。</p>}
        {data.result && <>
          <h2>第 {data.result.number} 步 · {data.result.agent}</h2>
          {data.result.verdict && <strong>审查结论 · {data.result.verdict}</strong>}
          <pre>{data.result.text}</pre>
        </>}
        {access.files&&data.files?.length>0 && <><h2>交付文件</h2><Files page={data} key={cursor}/></>}
      </article>}
      {(next || cursors.length>1) && <div className="pager">
        <button disabled={cursors.length===1} onClick={()=>{setData(undefined);setCursors(cursors.slice(0,-1));window.scrollTo(0,0)}}>上一页</button>
        <span>{cursors.length}</span>
        <button disabled={!next} onClick={()=>{if(next){setData(undefined);setCursors([...cursors,next]);window.scrollTo(0,0)}}}>下一页</button>
      </div>}
      </>}
    </main>
    <PhoneNav current={dispatch?"dispatch":"tasks"} canList canDispatch={access.canDispatch} canView={canView} unread={unread}
      onOpen={page=>{
        if(dispatch && page==="dispatch") return window.scrollTo(0,0);
        if(canLeave.current?.()===false) return;
        if(page==="home") return onExit();
        if(page==="accounts") return onAccounts();
        if(page==="tasks") setListPages([""]);
        navigate("");
        setDispatch(page==="dispatch");
        setRetry(v=>v+1);
      }}/>
  </div>;
}
