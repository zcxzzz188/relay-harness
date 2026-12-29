import { useEffect, useImperativeHandle, useRef, useState, type Ref } from "react";
import { invoke } from "@tauri-apps/api/core";
import { displayTitle } from "../progress";
import {
  takeoverLiveEfforts,
  takeoverLiveModels,
  takeoverOtherAgentsNotice,
  takeoverQueryNotice,
  type TakeoverQueryStatus,
} from "../modelSettings";
import type { AgentCapability, AgentKind, AgentModelSelection, AttachmentUpload, ModelSettingsPayload } from "../types";
import { desktopBridge, runSerialized, WorkspaceProtocolError } from "./workspace";
import { messages, type Connection } from "./connection";
import { batchAction, type BatchTarget, canReplaceTakeover, chooseModel, dispatchOpenMeta, dispatchOptions, protocolLabel, sendWhenIdle, visibleActions, type DispatchSupport } from "./protocol";

type Model = {agent:string;model:string;preferred:boolean;efforts:Record<string,string>};
type Catalog = {
  projects:{id:string;name:string}[];
  sessions:{id:string;name:string;project:string;allowed:string[]}[];
  models:Model[];
  live?:Record<string,boolean>;
  notes?:Record<string,string>;
};
type Receipt = {state:string;reason:string;id:string;task:string;session?:string};
type Line = {agent:string;model:string;effort:string;instruction:string};
export type StepConfig = Partial<Line> & {pending?:boolean;requested?:string;supplement?:boolean};
export type Approval={key:string;step:number;agent:string;tool:string;summary:string;detail:string};
type Target = {approvals?:Approval[];mode?:string;live_key?:string;id:string;task:string;status:string;expected?:number;revision?:string;allowed?:string[];original?:StepConfig;actions?:string[]};
type Query = {operation:string;id?:string;key?:string;revision?:string;payload?:string};
const names:Record<string,string> = {Gpt:"GPT",Gemini:"Gemini"};
const verbs:Record<string,string> = {dispatch:"派发",approval:"处理审批",message:"发消息",correct:"更正指令",interrupt:"打断当前步骤",pause:"暂停",resume:"按原配置继续",takeover:"接手"};
const levels=["low","medium","high","xhigh","max","ultra"];
const empty:Line={agent:"Gpt",model:"",effort:"",instruction:""};

async function send<T>(query:Query) {
  return runSerialized(() => invoke<Connection & {page?:{data:T}}>("connection",{action:"tasks",query}));
}

export async function runBatchAction(item: BatchTarget | undefined, operation: Parameters<typeof batchAction>[1],
  selection?: Parameters<typeof batchAction>[2], scope?: string) {
  const query = batchAction(item, operation, selection);
  const previous = scope && localStorage.getItem(scope);
  const key = previous || Array.from(crypto.getRandomValues(new Uint8Array(16)), x => x.toString(16).padStart(2, "0")).join("");
  if (scope) localStorage.setItem(scope, key);
  const reply = await sendWhenIdle(() => send<Receipt>(previous ? {operation:"receipt",key} : {...query,key}),
    { stopped: () => document.hidden });
  const receipt = reply.page?.data;
  if (scope && (receipt || reply.state === "busy" && !previous)) localStorage.removeItem(scope);
  if (!receipt || !["accepted", "done"].includes(receipt.state)) {
    throw new Error(receipt?.reason || messages[reply.state] || "未收到回执，请刷新对话核对当前状态。");
  }
}

function catalogToCapabilities(catalog: Catalog): AgentCapability[] {
  const agents: AgentKind[] = ["Gpt", "Gemini"];
  return agents.map((agent) => {
    const rows = catalog.models.filter((m) => m.agent === agent);
    const liveFlag = catalog.live?.[agent];
    const queriedLive = liveFlag ?? rows.length > 0;
    const modelEfforts: Record<string, string[]> = {};
    const allEfforts = new Set<string>();
    for (const row of rows) {
      const supported = Array.from(new Set(Object.values(row.efforts).filter(Boolean)));
      modelEfforts[row.model] = supported;
      supported.forEach((e) => allEfforts.add(e));
    }
    return {
      agent,
      name: names[agent] || agent,
      models: rows.map((m) => m.model),
      efforts: Array.from(allEfforts),
      model_efforts: modelEfforts,
      queried_live: queriedLive,
      note: queriedLive ? null : catalog.notes?.[agent] || "桌面端暂未实时查到该 Agent 可用模型",
    };
  });
}

function catalogToDefaults(catalog: Catalog): Record<string, AgentModelSelection> {
  const defaults: Record<string, AgentModelSelection> = {};
  for (const agent of ["Gpt", "Gemini"] as AgentKind[]) {
    const preferred = chooseModel(catalog.models, agent);
    if (!preferred) continue;
    const efforts = Array.from(new Set(Object.values(preferred.efforts).filter(Boolean)));
    defaults[names[agent] || agent] = {
      model: preferred.model,
      effort: efforts.find((e) => e === "medium") || efforts[0] || "",
      available_efforts: efforts,
    };
  }
  return defaults;
}

export function Control({support,instance,scope,enabled,target,detailId,dispatch,draft,open,refresh,disconnect,canLeave,submitting}:{
  detailId:string;
  draft?:{
    project:string; session:string; allowed:string[]; title:string; requirements:string;
    attachments:AttachmentUpload[]; submitted:()=>void;
  };
  canLeave:Ref<(back?:boolean)=>boolean>;
  submitting?:{current:boolean};
  support:DispatchSupport & {workspace?:boolean;livePause?:boolean};instance:string;scope?:string;enabled:boolean;target?:Target;dispatch:boolean;open:(id:string,meta?:{sessionId?:string;task?:string})=>void;refresh:()=>void;disconnect:(c:Connection)=>void;
}) {
  const {extended,dispatchFields,uploads:canUpload,workspace:canWorkspace}=support;
  const storage="operations."+instance+(scope?"."+scope:"");
  const originals=useRef(new Map<string,Query>());
  // A stored target alone does not prove that a queued operation was accepted.
  const [accepted,setAccepted]=useState<string[]>([]);
  const [pending,setPending]=useState<Record<string,string>>(()=>JSON.parse(localStorage.getItem(storage)||"{}"));
  const [missing,setMissing]=useState<string[]>([]);
  const [verb,setVerb]=useState("");
  const [catalog,setCatalog]=useState<Catalog>();
  const [refreshCatalog,setRefreshCatalog]=useState(false);
  const [takeoverCaps,setTakeoverCaps]=useState<AgentCapability[]>([]);
  const [takeoverDefaults,setTakeoverDefaults]=useState<Record<string,AgentModelSelection>>({});
  const [takeoverQuery,setTakeoverQuery]=useState<{status:TakeoverQueryStatus;error:string|null}>({status:"idle",error:null});
  const takeoverSeq=useRef(0);
  const takeoverBridge=useRef<ReturnType<typeof desktopBridge>|null>(null);
  const [preview,setPreview]=useState<Query>();
  const actionsRef=useRef<HTMLDivElement>(null);
  const wasPreview=useRef(false);
  useEffect(()=>{
    if(preview || wasPreview.current) actionsRef.current?.scrollIntoView({block:"nearest"});
    wasPreview.current=!!preview;
  },[preview]);
  const [info,setInfo]=useState("");
  const [busy,setBusy]=useState(false);
  const lock=useRef(false);
  const initial=useRef(draft).current;
  const [project,setProject]=useState(initial?.project ?? "");
  const [session,setSession]=useState(initial?.session ?? "");
  const [allowed,setAllowed]=useState(initial?.allowed ?? ["Gpt","Gemini"]);
  const first={...empty,agent:initial?.allowed[0] || empty.agent};
  const [sessionName,setSessionName]=useState("");
  const [expectedReturn,setExpectedReturn]=useState("");
  const [checkpoints,setCheckpoints]=useState("");
  const [title,setTitle]=useState(initial?.title ?? "");
  const [requirements,setRequirements]=useState(initial?.requirements ?? "");
  const dispatchTitle=title.trim() || Array.from(requirements.trim().split(/[\r\n]/)[0]).slice(0,20).join("");
  const [uploads,setUploads]=useState<File[]>([]);
  const attached=canUpload ? initial?.attachments ?? [] : [];
  const [files,setFiles]=useState("");
  const [lines,setLines]=useState<Line[]>([first]);
  const [mode,setMode]=useState("Serial");
  const [request,setRequest]=useState("");
  const [decision,setDecision]=useState("");
  const approval=target?.approvals?.find(a=>a.key===request);
  const chat=verb==="message"||verb==="correct";
  const compose=dispatch||chat;
  const current=dispatch?"dispatch":verb;
  const pauseLive = current==="pause" && target?.status==="running" && support.livePause;
  const existing=catalog?.sessions.find(s=>s.id===session && s.project===project);
  const agents=(dispatch?(session ? existing?.allowed ?? [] : allowed):target?.allowed||[])
    .filter(agent=>protocolLabel(names,agent));
  const latest=useRef({open,refresh,disconnect});
  latest.current={open,refresh,disconnect};
  const delay=useRef(0);
  function clearInputs(){
    setExpectedReturn("");setSessionName("");setCheckpoints("");setTitle("");setRequirements("");setFiles("");setUploads([]);setLines([empty]);
  }
  // Back unwinds the preview and the current operation before leaving the task.
  useImperativeHandle(canLeave,()=> (back=false)=>{
    if(lock.current) return false;
    if(back && preview){setPreview(undefined);return false}
    const edited=lines.some(line=>line.model || line.effort || line.instruction);
    const dirty=dispatch
      ? edited || lines.length>1 || lines[0].agent!==first.agent || mode!=="Serial" ||
        project!==initial?.project || session!==initial?.session || allowed.join()!==initial?.allowed.join() ||
        sessionName || expectedReturn || checkpoints || title!==initial?.title ||
        requirements!==initial?.requirements || uploads.length || files
      : verb && (edited || decision);
    if(dirty && !window.confirm("离开会丢弃未提交的内容，确定离开？")) return false;
    if(back && verb){setVerb("");return false}
    return true;
  });
  // A relay refresh clears the server snapshot. Keep only the draft for this route.
  useEffect(()=>{
    takeoverSeq.current++;
    takeoverBridge.current?.close();
    takeoverBridge.current=null;
    setTakeoverQuery({status:"idle",error:null});
    setPreview(undefined);setVerb("");setLines([first]);setCatalog(undefined);setRefreshCatalog(false);setMode("Serial");
  },[instance,scope,dispatch,detailId]);
  const unavailable=!!(verb && !dispatch && target && !target.actions?.includes(verb));
  useEffect(()=>{
    if(unavailable){
      setPreview(undefined);setVerb("");setInfo("可用操作已变化，请重新选择。");
    }
  },[unavailable]);
  useEffect(()=>{
    if(!extended)setMode("Serial");
    if(!canUpload)setUploads([]);
    setPreview(undefined);
  },[extended,dispatchFields,canUpload]);
  useEffect(()=>{
    if(!enabled){
      setPreview(undefined);
      if(scope){
        setCatalog(undefined);setInfo("");setAccepted([]);
        setRequest("");setDecision("");
        setVerb(v=>v==="message"||v==="correct"||v==="takeover" ? v : "");
      }
    }
  },[enabled,scope]);
  function remember(key:string,id?:string){
    const next:Record<string,string>=JSON.parse(localStorage.getItem(storage)||"{}");
    if(id===undefined){delete next[key];originals.current.delete(key)}else next[key]=id;
    setMissing(keys=>keys.filter(k=>k!==key));
    localStorage.setItem(storage,JSON.stringify(next));
    setPending(next);
  }
  function handle(key:string,r:Receipt,submitted:boolean){
    setInfo(r.reason);
    originals.current.delete(key);
    if(scope&&r.state==="rejected"){setCatalog(undefined);setPreview(undefined)}
    if(scope)setAccepted(keys=>r.state==="accepted" ?
      (keys.includes(key)?keys:[...keys,key]) : keys.filter(k=>k!==key));
    if(r.state!=="accepted")remember(key);
    else if(submitted || pending[key]==="")remember(key,r.id);
    const openMeta = dispatch ? dispatchOpenMeta(r, session, submitted) : undefined;
    if(!submitted && pending[key]==="" && r.id && ["done","accepted"].includes(r.state)){
      clearInputs();
      latest.current.open(r.id, openMeta);
    }
    if(submitted){
      setPreview(undefined);setVerb("");
      if(r.state==="accepted" || r.state==="done"){
        clearInputs();
        initial?.submitted();
        latest.current.open(r.id, openMeta);
      }
      latest.current.refresh();
    }else if(r.state!=="accepted")latest.current.refresh();
  }
  function error(link:Connection){
    if(["revoked","unpaired","incompatible"].includes(link.state)||scope&&link.state!=="oversize")latest.current.disconnect(link);
    if(link.state==="limited")delay.current=Date.now()+(link.retry_after||60)*1000;
    setInfo(link.state==="oversize"?"内容过长，请缩短后重新确认。":messages[link.state]||"连接失败，请检查桌面状态。");
  }

  async function refreshTakeoverModels(){
    const seq=++takeoverSeq.current;
    takeoverBridge.current?.close();
    takeoverBridge.current=null;
    setTakeoverQuery({status:"loading",error:null});
    try{
      if(canWorkspace){
        const bridge=desktopBridge(latest.current.disconnect);
        takeoverBridge.current=bridge;
        try{
          const payload=await bridge.invoke<ModelSettingsPayload>("get_model_settings",{refresh:true});
          if(seq!==takeoverSeq.current)return;
          setTakeoverCaps(payload.capabilities);
          setTakeoverDefaults(payload.selections);
          setTakeoverQuery({status:"ready",error:null});
          setLines(prev=>{
            if(!prev.length)return prev;
            const line=prev[0];
            const cap=payload.capabilities.find(c=>c.agent===line.agent);
            const orig=line.agent===target?.original?.agent ? target.original.model || "" : "";
            const effective=line.model.trim() || orig || payload.selections[names[line.agent]||line.agent]?.model || "";
            const available=takeoverLiveEfforts(cap,effective);
            if(line.effort && available.length && !available.includes(line.effort)){
              return [{...line,effort:""},...prev.slice(1)];
            }
            return prev;
          });
          return;
        }finally{
          bridge.close();
          if(takeoverBridge.current===bridge)takeoverBridge.current=null;
        }
      }
      const deadline=Date.now()+22000;
      for(;;){
        if(seq!==takeoverSeq.current)return;
        if(document.hidden){
          setTakeoverQuery({status:"error",error:"应用已切到后台，请点击刷新模型重试"});
          return;
        }
        if(Date.now()>deadline){
          setTakeoverQuery({status:"error",error:"查询超时，请点击刷新重试"});
          return;
        }
        const reply=await send<Catalog>({operation:"catalog"});
        if(seq!==takeoverSeq.current)return;
        if(document.hidden){
          setTakeoverQuery({status:"error",error:"应用已切到后台，请点击刷新模型重试"});
          return;
        }
        if(reply.page?.data){
          setCatalog(reply.page.data);
          setTakeoverCaps(catalogToCapabilities(reply.page.data));
          setTakeoverDefaults(catalogToDefaults(reply.page.data));
          setTakeoverQuery({status:"ready",error:null});
          return;
        }
        if(reply.state==="busy"){
          await new Promise(resolve=>setTimeout(resolve,350));
          continue;
        }
        if(["revoked","unpaired","incompatible"].includes(reply.state)||(scope&&reply.state!=="oversize")){
          latest.current.disconnect(reply);
        }
        setTakeoverQuery({status:"error",error:messages[reply.state]||"未能查询到可用模型"});
        return;
      }
    }catch(err){
      if(seq!==takeoverSeq.current)return;
      setTakeoverQuery({status:"error",error:err instanceof Error ? err.message : String(err)});
    }
  }

  useEffect(()=>{
    if(!enabled || verb!=="takeover"){
      takeoverSeq.current++;
      takeoverBridge.current?.close();
      takeoverBridge.current=null;
      setTakeoverQuery({status:"idle",error:null});
      return;
    }
    void refreshTakeoverModels();
    return ()=>{
      takeoverSeq.current++;
      takeoverBridge.current?.close();
      takeoverBridge.current=null;
    };
  },[enabled,verb,canWorkspace,instance,scope,detailId]);

  useEffect(()=>{
    if(!enabled)return;
    let ended=false, timer:number;
    async function sync(){
      if(ended)return;
      if(!document.hidden&&!lock.current&&Date.now()>=delay.current){
        try{
          for(const key of Object.keys(pending)){
            if(ended||document.hidden||lock.current)return;
            const reply=await send<Receipt>({operation:"receipt",key});
            if(ended||document.hidden)return;
            if(reply.page){
              setMissing(keys=>keys.filter(k=>k!==key));
              handle(key,reply.page.data,false);
            }
            else if(reply.state==="missing"){
              // A delayed POST can still arrive after this lookup. A manual
              // retry for this target must compete under the original key.
              setMissing(keys=>keys.includes(key)?keys:[...keys,key]);
              setInfo(scope&&!originals.current.has(key)?"暂未查到回执。请在桌面核实，原请求内容已不在手机内存中。":"暂未查到回执。请先核对任务。再次确认同一操作将沿用原请求键。");
            }else {
              if(reply.state!=="busy"){
                error(reply);
                if(scope)return;
              }
              break;
            }
          }
          if(!ended&&!document.hidden&&!lock.current&&(!catalog||refreshCatalog)&&compose){
            const reply=await send<Catalog>({operation:"catalog"});
            if(ended||document.hidden)return;
            if(reply.state!=="busy")setRefreshCatalog(false);
            if(reply.page)setCatalog(reply.page.data);
            else if(reply.state!=="busy")error(reply);
          }
        }catch{if(!ended){
          setRefreshCatalog(false);
          if(scope)error({state:"interrupted",paired:true});
          else setInfo("连接中断，恢复后仅查询回执。");
        }}
      }
      if(!ended) timer=window.setTimeout(sync,Math.max(3000,Object.keys(pending).length*2000));
    }
    void sync();
    return ()=>{ended=true;clearTimeout(timer)};
  },[pending,enabled,catalog,refreshCatalog,compose,storage]);

  const modelFor=(line:Line)=>{
    const models=catalog?.models??[];
    if(!dispatch && !line.model && line.agent===target?.original?.agent)
      return chooseModel(models,line.agent,target.original.model) ?? chooseModel(models,line.agent);
    return chooseModel(models,line.agent,line.model);
  };
  const selectedModel=(line:Line)=>modelFor(line)?.model;
  const waiting=Object.keys(pending).filter(k=>pending[k]===(dispatch?"":target?.id));
  const retryKey=waiting.find(k=>missing.includes(k));
  function review(){
    if(!enabled)return;
    const id=dispatch?"":target?.id||"";
    let body:object;
    if(dispatch){
      if(session && !existing)return setInfo("会话或项目已变化，请重新选择。");
      if(!dispatchFields&&!project)return setInfo("当前电脑要求先选择项目。");
      if(!agents.length||!requirements.trim())return setInfo("请选择会话准入并填写任务要求。");
      const steps=lines.map(line=>({...line,model:selectedModel(line)}));
      const invalid=steps.findIndex((s,i)=>!agents.includes(s.agent)||!s.model||!modelFor(lines[i])?.efforts[s.effort]||!s.instruction.trim());
      if(invalid>=0)return setInfo("请检查第 "+(invalid+1)+" 步的准入、模型、档位和指令。");
      body={...dispatchOptions(support,{mode,taskId:"",session,sessionName,checkpoints,expectedReturn}),
        project,session:session||undefined,allowed:session?undefined:agents,title:dispatchTitle,requirements,steps,
        files:files.trim()?files.trim().split(/\r?\n/).map(v=>v.trim()):[]};
    }else{
      if(!target?.id||!target.actions?.includes(current)||!target.revision)return setInfo("缺少任务信息或任务已变化，请刷新后再试。");
      if (pauseLive || current==="interrupt") {
        try {
          setPreview(batchAction(target, pauseLive ? "pauseLive" : "interrupt"));
          setInfo("");
        } catch (error) { setInfo(String(error)); }
        return;
      }
      if (!target.expected || current==="correct" && !target.live_key)
        return setInfo("缺少当前步骤的信息，请刷新任务后再试。");
      const line=lines[0];
      if(current==="takeover"&&!agents.includes(line.agent))return setInfo("请选择已准入的接手 Agent。");
      if(chat&&(!agents.includes(line.agent)||!modelFor(line)?.efforts[line.effort]||!line.instruction.trim()))
        return setInfo("请选择准入的 Agent、模型、档位并输入消息。");
      if(current==="approval"&&(!approval||!decision))return setInfo("请选择待审批操作和决定。");
      body={batch:id,expected:target.expected,kind:current==="approval"?decision:current==="pause"?target.status:
        current==="correct"?target.live_key:undefined,
        ...(current==="approval"?{extra:request}:{}),
        ...(chat?{agent:line.agent,model:modelFor(line)?.model,effort:line.effort,extra:line.instruction.trim()}:{}),
        ...(current==="takeover"?{agent:line.agent,model:line.model||undefined,effort:line.effort||undefined,extra:line.instruction}: {})};
    }
    setInfo("");
    setPreview({operation:current,id,revision:dispatch?"":target?.revision||"",payload:JSON.stringify(body)});
  }
  async function confirm(){
    if(!preview||blocked||lock.current||document.hidden||Date.now()<delay.current)return;
    if(!dispatch && (preview.id!==target?.id||preview.revision!==target?.revision||!target?.actions?.includes(preview.operation))){
      setInfo("任务已变化，请重新确认。");setPreview(undefined);return;
    }
    if(current==="approval"&&!approval){setInfo("审批状态已变化，请重新核对。");setPreview(undefined);return}
    const payload=JSON.parse(preview.payload!);
    if(((current==="interrupt"||current==="correct") && payload.kind!==target?.live_key) ||
       (pauseLive && payload.live_key!==target?.live_key)){
      setInfo("运行步骤已变化，请重新确认。");setPreview(undefined);return;
    }
    if(scope && retryKey) {
      const prior=originals.current.get(retryKey);
      if(!prior||prior.operation!==preview.operation||prior.id!==preview.id||prior.revision!==preview.revision||prior.payload!==preview.payload){
        setPreview(undefined);setInfo("原请求仍待核实，只能用原内容和修订重试。");return;
      }
    }
    lock.current=true;if(submitting)submitting.current=true;setBusy(true);
    const key=retryKey||Array.from(crypto.getRandomValues(new Uint8Array(16)),x=>x.toString(16).padStart(2,"0")).join("");
    try{
      if(scope)originals.current.set(key,preview);
      remember(key,preview.id||"");
      if(dispatch && canUpload && (attached.length || uploads.length)) {
        const attachments=await Promise.all(uploads.map(async file=>{
          const data_base64=await new Promise<string>((resolve,reject)=>{
            const reader=new FileReader();
            reader.onload=()=>resolve(String(reader.result).split(",")[1]);
            reader.onerror=()=>reject(reader.error);
            reader.readAsDataURL(file);
          });
          return {file_name:file.name,mime_type:file.type,data_base64};
        }));
        const bridge=desktopBridge(disconnect);
        try {
          const payload=JSON.stringify({...JSON.parse(preview.payload!),attachments:[...attached,...attachments]});
          handle(key,await bridge.invoke<Receipt>("dispatch",{key,payload}),true);
        } finally { bridge.close(); }
        return;
      }
      const reply=await sendWhenIdle(()=>send<Receipt>({...preview,key}),{stopped:()=>document.hidden});
      if (preview.operation === "takeover" && reply.state !== "busy") {
        const receipt = reply.page?.data;
        window.alert(receipt ? "接手反馈 · " + receipt.reason :
          "未收到接手回执，请刷新任务核对状态，避免重复提交。");
      }
      if(reply.page)handle(key,reply.page.data,true);
      else if(["busy","forbidden","revoked","limited","oversize","unpaired","incompatible"].includes(reply.state)||scope&&reply.state==="unauthorized"){
        if(!retryKey)remember(key);
        if(reply.state==="busy")setInfo("正在刷新，本次未提交，请稍后重新确认。");
        else error(reply);
        latest.current.refresh();
      }else if(scope)error(reply);
      else setInfo("未收到回执，将查询桌面，请勿重复提交。");
    }catch(err){
      if(preview.operation==="takeover")window.alert("接手结果待核实，请恢复连接后查看任务回执。");
      if(err instanceof WorkspaceProtocolError){
        if(err.duringUpload&&!retryKey)remember(key);
        return;
      }
      if(scope)error({state:"interrupted",paired:true});
      else setInfo("未能确认提交结果，请核对桌面任务。");
    }
    finally{lock.current=false;if(submitting)submitting.current=false;setBusy(false);setPreview(undefined)}
  }

  const blocked=busy||!enabled||!!(scope&&retryKey&&!originals.current.has(retryKey))||
    (!retryKey&&waiting.length>0&&(dispatch||target?.status!=="queued"||!!scope&&waiting.some(k=>!accepted.includes(k))));
  const update=(i:number,line:Line)=>setLines(lines.map((v,j)=>j===i?line:v));
  const show=dispatch||!!target;
  const label=(v:string)=>v==="resume"&&target?.original?.pending?"继续接手":verbs[v];
  return <section className="control">
    {info&&(!dispatch||!catalog)&&<div role="status">{info}</div>}
    {Object.keys(pending).length>0&&<p>正在核对 {Object.keys(pending).length} 条回执，不会自动重新提交。</p>}
    {show&&enabled&&!current&&target&&visibleActions(target.mode,target.actions??[],target.original?.pending)
      .filter(v=>verbs[v] && (!target.allowed || agents.length || !["takeover","resume","message","correct"].includes(v))).map(v=><button key={v} disabled={blocked} onClick={()=>{
      setVerb(v);setInfo("");setRequest(target.approvals?.[0]?.key||"");setDecision("");setLines([{...empty,agent:agents.find(a=>a===target.original?.agent)||agents[0]||"Gpt"}]);
    }}>{v==="pause"&&target.status==="quota"?"暂停自动恢复":label(v)}</button>)}
    {target&&enabled&&!target.actions?.length&&["queued","running","paused","quota"].includes(target.status)&&
      <p>此批次当前没有可安全执行的操作，请在桌面核对项目、队列或检查点。</p>}
    {show&&enabled&&current&&<article>
      {!dispatch&&<h2>{label(current)}</h2>}
      {verb==="message"&&<p>沿用本会话的项目、准入与上下文，按顺序执行，不打断正在运行的步骤。</p>}
      {verb==="correct"&&<p>打断本批次正在执行的步骤，优先在原会话执行新指令。原批次不会自动继续，已产生的修改保留。</p>}
      {verb==="interrupt"&&<p>将打断本批次所有正在运行的步骤，保留已产生的修改和其他排队任务。</p>}
      {compose&&!catalog?<p>正在读取可用项目与模型…</p>:<>
        <fieldset disabled={!!preview||busy}>
          {verb==="approval"&&<>
            <label>待审批操作<select value={request} onChange={e=>{setRequest(e.target.value);setDecision("")}}>
              {target?.approvals?.map(a=><option key={a.key} value={a.key}>第 {a.step} 步 · {a.agent} · {a.tool}</option>)}
            </select></label>
            {approval?<><strong>{approval.summary}</strong><pre>{approval.detail}</pre>
              <label>决定<select value={decision} onChange={e=>setDecision(e.target.value)}>
                <option value="">核对完整操作后选择</option><option value="deny">拒绝</option><option value="allow">批准本次操作</option>
              </select></label></>:<p>申请已变化，请取消后重新核对。</p>}
          </>}
          {dispatch&&catalog&&<>
            {initial?.session ? <small>{existing ? "当前对话 · "+displayTitle(existing.name) : "会话或项目已变化，请重新打开对话。"}</small> : <details open={!dispatchFields}>
              <summary>{catalog.projects.find(p=>p.id===project)?.name || (dispatchFields?"无项目":"选择项目")} · {agents.map(a=>names[a]).join(" / ")}</summary>
              <label>项目<select value={project} onChange={e=>{setProject(e.target.value);setSession("")}}>
                <option value="" disabled={!dispatchFields}>{dispatchFields?"无项目 · 新对话":"请选择项目"}</option>
                {catalog.projects.map(p=><option key={p.id} value={p.id}>{p.name}</option>)}
              </select></label>
              {!canWorkspace&&<label>会话<select value={session} onChange={e=>setSession(e.target.value)}><option value="">新建会话</option>
                {catalog.sessions.filter(s=>s.project===project).map(s=><option key={s.id} value={s.id}
                  disabled={!s.allowed.some(a=>protocolLabel(names,a))}>{displayTitle(s.name)}</option>)}
              </select></label>}
              <div className="choices">准入{Object.entries(names).map(([a,name])=><label key={a}>
                <input type="checkbox" disabled={!!existing || agents.length===1 && agents.includes(a)} checked={agents.includes(a)} onChange={e=>setAllowed(e.target.checked?[...allowed,a]:allowed.filter(v=>v!==a))}/>{name}
              </label>)}</div>
            </details>}
            {extended&&<label>执行方式<select value={mode} onChange={e=>setMode(e.target.value)}>
              <option value="Serial">串行 · 按步骤顺序执行</option><option value="Parallel">并发 · 独立步骤同时执行</option>
            </select></label>}
            {attached.map((file,i)=><small key={i}>随消息发送 · {file.file_name}</small>)}
            <label>任务要求<textarea rows={2} value={requirements} onChange={e=>setRequirements(e.target.value)}/></label>
          </>}
          {compose&&catalog&&lines.map((line,i)=>{
            const model=modelFor(line);
            return <div key={i} className="step-edit">
              <div className="step-edit-head">
                <strong>{dispatch?"第 "+(i+1)+" 步":"回复配置"}</strong>
                {i===0&&<button type="button" className="back" disabled={refreshCatalog} onClick={()=>{setInfo("");setRefreshCatalog(true)}}>{refreshCatalog?"刷新中…":"刷新模型"}</button>}
              </div>
              <select aria-label="执行 Agent" value={agents.includes(line.agent)?line.agent:""} onChange={e=>update(i,{...line,agent:e.target.value,model:"",effort:""})}>
                <option value="" disabled>选择 Agent</option>{agents.map(a=><option key={a} value={a}>{names[a]}</option>)}
              </select>
              {dispatch&&dispatchFields ? <><input aria-label="模型" list={"models-"+i} value={line.model} placeholder={model?.model||"输入或选择列表中的模型"}
                onChange={e=>update(i,{...line,model:e.target.value,effort:""})}/>
                <datalist id={"models-"+i}>{catalog.models.filter(m=>m.agent===line.agent).map(m=><option key={m.model} value={m.model}/>)}</datalist></> :
              <select aria-label="模型" value={model?.model||""} onChange={e=>update(i,{...line,model:e.target.value,effort:""})}>
                {catalog.models.filter(m=>m.agent===line.agent).map(m=><option key={m.model}>{m.model}</option>)}
              </select>}
              {!model&&<p role="alert">当前列表中未找到该模型，请刷新模型或重新选择。</p>}
              <select aria-label="推理档位" disabled={!model} value={line.effort} onChange={e=>update(i,{...line,effort:e.target.value})}>
                <option value="">按本步难度选择推理档位</option>
                {levels.filter(e=>model?.efforts[e]).map(e=><option key={e} value={e}>{e}{model?.efforts[e]!==e?" → "+model?.efforts[e]:""}</option>)}
              </select>
              <textarea aria-label="指令" rows={3} placeholder={dispatch?"步骤指令":"输入要发给 Agent 的内容"} value={line.instruction} onChange={e=>update(i,{...line,instruction:e.target.value})}/>
              {!preview&&lines.length>1&&<button className="back" onClick={()=>setLines(lines.filter((_,j)=>i!==j))}>删除本步</button>}
            </div>
          })}
          {verb==="takeover"&&lines.slice(0,1).map((line,i)=>{
            const cap=takeoverCaps.find(c=>c.agent===line.agent);
            const liveModels=takeoverLiveModels(cap);
            const origModel=line.agent===target?.original?.agent ? target.original.model?.trim() || "" : "";
            const defaultModel=takeoverDefaults[names[line.agent]||line.agent]?.model?.trim() || "";
            const effectiveModel=line.model.trim() || origModel || defaultModel;
            const liveEfforts=takeoverLiveEfforts(cap,effectiveModel);
            const notice=takeoverQueryNotice(names[line.agent]||line.agent,cap,takeoverQuery.status,takeoverQuery.error);
            const otherNotice=takeoverOtherAgentsNotice(agents as AgentKind[],line.agent as AgentKind,takeoverCaps,takeoverQuery.status);
            return <div key={i} className="step-edit">
              <div className="step-edit-head">
                <strong>接手配置</strong>
                <button type="button" className="back refresh-models" disabled={takeoverQuery.status==="loading"} onClick={()=>void refreshTakeoverModels()}>
                  {takeoverQuery.status==="loading"?"查询中…":"刷新模型"}
                </button>
              </div>
              {notice&&<p className={notice.kind==="error"?"takeover-alert":"takeover-status"} role={notice.kind==="error"?"alert":"status"}>{notice.text}</p>}
              {otherNotice&&<p className="takeover-status" role="status">{otherNotice}</p>}
              <select aria-label="执行 Agent" value={agents.includes(line.agent)?line.agent:""} onChange={e=>update(i,{...line,agent:e.target.value,model:"",effort:""})}>
                <option value="" disabled>选择 Agent</option>{agents.map(a=><option key={a} value={a}>{names[a]}</option>)}
              </select>
              <select aria-label="模型" value={line.model} onChange={e=>update(i,{...line,model:e.target.value,effort:""})}>
                <option value="">沿用原模型或新 Agent 默认值{origModel||defaultModel?`（${origModel||defaultModel}）`:""}</option>
                {origModel&&!liveModels.includes(origModel)&&<option value={origModel}>{origModel}（原配置）</option>}
                {line.model&&line.model!==origModel&&!liveModels.includes(line.model)&&<option value={line.model}>{line.model}</option>}
                {liveModels.map(m=><option key={m} value={m}>{m}</option>)}
                {takeoverQuery.status!=="loading"&&liveModels.length===0&&<option value="__takeover_empty__" disabled>暂未查到实时可用模型，请点击刷新</option>}
              </select>
              <select aria-label="推理档位" value={line.effort} onChange={e=>update(i,{...line,effort:e.target.value})}>
                <option value="">沿用原档位或默认值</option>
                {line.effort&&!liveEfforts.includes(line.effort)&&<option value={line.effort}>{line.effort}（原配置）</option>}
                {liveEfforts.map(e=><option key={e} value={e}>{e}</option>)}
              </select>
              {takeoverQuery.status!=="loading"&&liveModels.length>0&&effectiveModel&&liveEfforts.length===0&&
                <p className="takeover-status" role="status">未查到模型 {effectiveModel} 的可用推理强度，请在上方选择实时模型或刷新。</p>}
              <textarea aria-label="指令" rows={3} placeholder="补充指令（可选）" value={line.instruction} onChange={e=>update(i,{...line,instruction:e.target.value})}/>
            </div>
          })}
          {dispatch&&<>
            {!preview&&<button onClick={()=>setLines([...lines,{...empty,agent:agents[0]||"Gpt"}])}>添加{mode==="Parallel"?"并发":"串行"}步骤</button>}
            <details>
              <summary>标题、附件与返回选项</summary>
              <label>标题<input value={title} placeholder="默认取任务要求首行前 20 字" maxLength={120} onChange={e=>setTitle(e.target.value)}/></label>
              {dispatchFields&&!session&&<label>新会话名称<input placeholder="留空使用任务标题" value={sessionName} onChange={e=>setSessionName(e.target.value)}/></label>}
              {canUpload&&<label>输入附件<input type="file" multiple onChange={e=>{setUploads(Array.from(e.target.files??[]));e.target.value=""}}/>
                {uploads.map((f,i)=><span key={i}>{f.name}（{f.size} 字节）</span>)}
                {!!uploads.length&&<button onClick={()=>setUploads([])}>清空附件</button>}</label>}
              {dispatchFields&&<label>检查点<textarea rows={2} value={checkpoints} onChange={e=>setCheckpoints(e.target.value)}/></label>}
              {dispatchFields&&<label>预期返回内容<textarea rows={2} value={expectedReturn} onChange={e=>setExpectedReturn(e.target.value)}/></label>}
              <label>返回文件（可选）<textarea value={files} rows={2} placeholder={dispatchFields?"每行一个项目内电脑绝对路径，或单独填“审查所需”":"每行一个项目内电脑绝对路径"} onChange={e=>setFiles(e.target.value)}/></label>
            </details>
          </>}
        </fieldset>
        {current==="pause"&&<p>{target?.status==="running"?target.mode==="并发"?"暂停未完成的并发步骤，继续时将从这些步骤重新执行。":pauseLive?"暂停当前步骤并保留进度，接手时从这一步继续。":"当前步骤继续执行。若已是末步，将按实际结果结束。":target?.status==="quota"?"停止自动恢复，保留原步骤。":"停止排队，继续时重新入队。"}</p>}
        {target&&(current==="resume"||current==="takeover")&&<p>{target.original?.pending?"待接手配置":"原配置"} · {protocolLabel(names,target.original?.agent||"")} {target.original?.model} {target.original?.requested&&target.original.requested+" → "}{target.original?.effort}{target.original?.supplement&&" · 含补充指令"}。{target.original?.pending&&current==="takeover"&&"重新接手将替换这份配置和补充指令。"}请先核对已产生的操作，重试可能重复产生影响。</p>}
        {preview&&<><p>请核对以上内容，确认后将由桌面执行。</p>
          {dispatch&&<pre>{[mode==="Parallel"?"并发":"串行",existing?.name||dispatchFields&&sessionName||dispatchTitle,agents.join(" / "),dispatchTitle,requirements,...(dispatchFields?[checkpoints,expectedReturn]:[]),...lines.map((l,i)=>(i+1)+". "+names[l.agent]+" · "+selectedModel(l)+" · "+l.effort+" → "+(selectedModel(l)===modelFor(l)?.model?modelFor(l)?.efforts[l.effort]:"按桌面能力映射")+"\n"+l.instruction),...attached.map(f=>f.file_name),...uploads.map(f=>f.name),files].join("\n")}</pre>}
        </>}
        {dispatch&&info&&<div role="status">{info}</div>}
        <div className="control-actions" ref={actionsRef}>
          {!preview&&current==="resume"&&target&&canReplaceTakeover(target.mode,target.actions??[],target.original?.pending)&&
            <button className="back" disabled={blocked} onClick={()=>{setInfo("");setVerb("takeover")}}>修改接手配置</button>}
          {preview?<><button disabled={blocked} onClick={confirm}>确认{label(current)}</button>
          <button className="back" disabled={busy} onClick={()=>setPreview(undefined)}>返回修改</button></>:
          <button disabled={blocked||(compose&&refreshCatalog)} onClick={review}>预览{label(current)}</button>}
        {!dispatch&&!busy&&<button className="back" onClick={()=>{setVerb("");setPreview(undefined)}}>取消</button>}
        </div>
      </>}
      {!dispatch&&!catalog&&chat&&<button className="back" onClick={()=>setVerb("")}>取消</button>}
    </article>}
  </section>;
}

